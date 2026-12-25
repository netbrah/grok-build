//! Anthropic Messages API (`/v1/messages`) wire types.

use schemars::JsonSchema;
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};

use crate::presence::{RequestPresence, WirePresence};

// ============================================================================
// Request Types
// ============================================================================

/// POST /v1/messages request body
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MessagesRequest {
    // REQVALID-1 47b RED-3: fields are private; the getter surface and the
    // MessagesRequestBuilder are the only construction/read paths outside
    // this crate (serde keeps field-level attrs for wire parity).
    model: String,
    messages: Vec<Message>,
    max_tokens: u32,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    system: Option<SystemParam>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    tools: Option<Vec<ToolParam>>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    tool_choice: Option<ToolChoiceParam>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    temperature: Option<f32>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    top_p: Option<f32>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    top_k: Option<u32>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    stream: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    stop_sequences: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    thinking: Option<ThinkingConfig>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    output_config: Option<OutputConfig>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    metadata: Option<Metadata>,
    /// BETA `mcp_servers[]` (MSGW F1, apex-ayl.115): config-declared remote
    /// MCP servers, mapped from the pre-wire `McpServerDecl` form by the
    /// producer (`r#type: "url"`). Absent (None) on every row that does not
    /// declare one — byte-identical pre-cut bodies.
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    mcp_servers: Option<Vec<McpServerParam>>,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    context_management: Option<ContextManagement>,
}

/// Only the catalog's two versioned edits are representable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ContextEdit {
    #[serde(rename = "clear_thinking_20251015")]
    ClearThinking,
    #[serde(rename = "clear_tool_uses_20250919")]
    ClearToolUses,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextManagement {
    pub edits: Vec<ContextEdit>,
}

impl ContextManagement {
    pub(crate) fn supported(
        capabilities: crate::ContextManagementCapabilities,
        thinking: Option<&ThinkingConfig>,
    ) -> Option<Self> {
        let mut edits = Vec::new();
        if capabilities.clear_thinking_20251015
            && crate::request_validation::thinking_active(thinking)
        {
            edits.push(ContextEdit::ClearThinking);
        }
        if capabilities.clear_tool_uses_20250919 {
            edits.push(ContextEdit::ClearToolUses);
        }
        (!edits.is_empty()).then_some(Self { edits })
    }
}

impl MessagesRequest {
    // REQVALID-1 47b (D-4): the pub getter surface. The RED-3 privacy flip
    // turns these into the only in-crate read path; the fill seams below
    // are the only in-crate write path for the client message-defaults
    // funnel (mirroring `apply_message_defaults` semantics exactly).

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn max_tokens(&self) -> u32 {
        self.max_tokens
    }

    pub fn system(&self) -> Option<&SystemParam> {
        self.system.as_ref()
    }

    pub fn tools(&self) -> Option<&[ToolParam]> {
        self.tools.as_deref()
    }

    pub fn tool_choice(&self) -> Option<&ToolChoiceParam> {
        self.tool_choice.as_ref()
    }

    pub fn temperature(&self) -> Option<f32> {
        self.temperature
    }

    pub fn top_p(&self) -> Option<f32> {
        self.top_p
    }

    pub fn top_k(&self) -> Option<u32> {
        self.top_k
    }

    pub fn stream(&self) -> Option<bool> {
        self.stream
    }

    pub fn stop_sequences(&self) -> Option<&[String]> {
        self.stop_sequences.as_deref()
    }

    pub fn thinking(&self) -> Option<&ThinkingConfig> {
        self.thinking.as_ref()
    }

    pub fn output_config(&self) -> Option<&OutputConfig> {
        self.output_config.as_ref()
    }

    pub fn context_management(&self) -> Option<&ContextManagement> {
        self.context_management.as_ref()
    }

    pub(crate) fn enable_context_edits(&mut self, capabilities: crate::ContextManagementCapabilities) {
        self.context_management = ContextManagement::supported(capabilities, self.thinking());
    }

    pub fn metadata(&self) -> Option<&Metadata> {
        self.metadata.as_ref()
    }

    pub fn mcp_servers(&self) -> Option<&[McpServerParam]> {
        self.mcp_servers.as_deref()
    }

    /// Message-defaults fill: set `model` when empty (the
    /// `apply_message_defaults` seam — an explicit empty model is
    /// indistinguishable from unset here by design).
    pub fn fill_model(&mut self, model: String) {
        if self.model.is_empty() {
            self.model = model;
        }
    }

    /// Message-defaults fill: set `max_tokens` when 0 (N4: 0 means unset;
    /// the full u32 range incl. 0 is a VALID validated value, the default
    /// funnel simply never leaves it at 0).
    pub fn fill_max_tokens(&mut self, max_tokens: u32) {
        if self.max_tokens == 0 {
            self.max_tokens = max_tokens;
        }
    }

    /// Message-defaults fill: set `temperature` when unset.
    pub fn fill_temperature(&mut self, temperature: Option<f32>) {
        if self.temperature.is_none() {
            self.temperature = temperature;
        }
    }

    /// Message-defaults fill: set `top_p` when unset.
    pub fn fill_top_p(&mut self, top_p: Option<f32>) {
        if self.top_p.is_none() {
            self.top_p = top_p;
        }
    }

    /// Transport seam: the messages-wire funnel always streams
    /// (`create_message_stream_inner` parity — unconditional, not a
    /// default fill).
    pub fn set_stream(&mut self, stream: Option<bool>) {
        self.stream = stream;
    }
}

// ============================================================================
// REQVALID-1 47b (D-4): in-crate construction seam
// ============================================================================

/// REQVALID-1 47b (D-4): the in-crate construction parts for
/// `MessagesRequest`. The fields of `MessagesRequest` are private to this
/// module; the two sanctioned in-crate producers —
/// `request_builder::MessagesRequestBuilder::build` and the trusted
/// pipeline `build_messages_request` — route through
/// [`MessagesRequest::from_parts`]. Construction outside the crate stays a
/// compile error (the T3 D-6 fixture pins it).
#[derive(Debug, Clone, Default)]
pub(crate) struct MessagesRequestParts {
    pub(crate) model: String,
    pub(crate) messages: Vec<Message>,
    pub(crate) max_tokens: u32,
    pub(crate) system: Option<SystemParam>,
    pub(crate) tools: Option<Vec<ToolParam>>,
    pub(crate) tool_choice: Option<ToolChoiceParam>,
    pub(crate) temperature: Option<f32>,
    pub(crate) top_p: Option<f32>,
    pub(crate) top_k: Option<u32>,
    pub(crate) stream: Option<bool>,
    pub(crate) stop_sequences: Option<Vec<String>>,
    pub(crate) thinking: Option<ThinkingConfig>,
    pub(crate) output_config: Option<OutputConfig>,
    pub(crate) metadata: Option<Metadata>,
    pub(crate) mcp_servers: Option<Vec<McpServerParam>>,
    pub(crate) context_management: Option<ContextManagement>,
}

impl MessagesRequest {
    /// REQVALID-1 47b (D-4): in-crate construction from parts (see
    /// [`MessagesRequestParts`]). The only way in-crate code outside this
    /// module builds a `MessagesRequest`.
    pub(crate) fn from_parts(parts: MessagesRequestParts) -> Self {
        Self {
            model: parts.model,
            messages: parts.messages,
            max_tokens: parts.max_tokens,
            system: parts.system,
            tools: parts.tools,
            tool_choice: parts.tool_choice,
            temperature: parts.temperature,
            top_p: parts.top_p,
            top_k: parts.top_k,
            stream: parts.stream,
            stop_sequences: parts.stop_sequences,
            thinking: parts.thinking,
            output_config: parts.output_config,
            metadata: parts.metadata,
            mcp_servers: parts.mcp_servers,
            context_management: parts.context_management,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputConfig {
    /// Spec A0 (L92-99): optional-AND-nullable — Omitted/Null/Value never collapse.
    #[serde(default, skip_serializing_if = "RequestPresence::is_absent")]
    pub effort: RequestPresence<String>,
    /// Spec A0 (L92-99): optional-AND-nullable — Omitted/Null/Value never collapse.
    #[serde(default, skip_serializing_if = "RequestPresence::is_absent")]
    pub format: RequestPresence<OutputFormat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputFormat {
    JsonSchema { schema: serde_json::Value },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: MessageRole,
    pub content: MessageContent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemParam {
    Text(String),
    Blocks(Vec<TextBlock>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextBlock {
    #[serde(rename = "type")]
    pub r#type: String, // always "text"
    pub text: String,
    #[serde(
        default,
        deserialize_with = "crate::serde_helpers::rejecting_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_control: Option<CacheControl>,
}

/// A prompt-cache breakpoint marker.
///
/// `ttl` is the extended cache retention tier ("5m" or "1h"); `None`
/// (default) serializes no ttl field — the wire's 5m default. Probes S1/P2
/// (2026-09-15): the live proxy accepts `ttl: "1h"`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub r#type: String, // "ephemeral"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
}

impl CacheControl {
    /// The wire-default (5m) breakpoint — serializes no ttl field.
    pub fn ephemeral() -> Self {
        Self {
            r#type: "ephemeral".to_owned(),
            ttl: None,
        }
    }
    /// A breakpoint on the extended retention tier (e.g. "1h").
    pub fn ephemeral_with_ttl(ttl: impl Into<String>) -> Self {
        Self {
            r#type: "ephemeral".to_owned(),
            ttl: Some(ttl.into()),
        }
    }
}

/// Maps a configured retention tier onto the wire: only "1h" emits a ttl
/// field; "5m"/absent = the wire default (no field); any other value is a
/// config typo mapped to the 5m default (the config layer warns).
pub fn cache_control_ttl(ttl: Option<&str>) -> Option<&str> {
    match ttl {
        Some("1h") => Some("1h"),
        None | Some("5m") => None,
        Some(_) => None,
    }
}

/// `skip_serializing_if` guard for `ContentBlock::ToolResult.is_error`:
/// the wire omits the field on success (never emits `"is_error": false`).
fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Serialize)]
#[serde(transparent)]
pub struct Caller(serde_json::Value);

impl std::fmt::Debug for Caller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caller").finish_non_exhaustive()
    }
}

impl<'de> Deserialize<'de> for Caller {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("caller must be an object"))?;
        let valid = match object.get("type").and_then(serde_json::Value::as_str) {
            Some("direct") => true,
            Some("code_execution_20250825" | "code_execution_20260120") => object
                .get("tool_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| !id.is_empty()),
            _ => false,
        };
        if !valid {
            return Err(serde::de::Error::custom("unsupported or malformed caller"));
        }
        crate::conversation::native_search_history::native_encoded_len(
            &value,
            crate::request_validation::MAX_ENCODED_MESSAGES_REQUEST_BYTES,
        )
        .map_err(|_| serde::de::Error::custom("caller exceeds the retention limit"))?;
        Ok(Self(value))
    }
}

impl Caller {
    // Missing uses the field default; a present null must still fail validation.
    fn deserialize_present<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Self>, D::Error> {
        Self::deserialize(deserializer).map(Some)
    }
}

#[derive(Clone)]
pub struct TextCitation(serde_json::Value);

impl std::fmt::Debug for TextCitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextCitation").finish_non_exhaustive()
    }
}

impl Serialize for TextCitation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TextCitation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("citation must be an object"))?;
        let string = |field| object.get(field).is_some_and(serde_json::Value::is_string);
        let nullable_string = |field| {
            matches!(
                object.get(field),
                Some(serde_json::Value::Null | serde_json::Value::String(_))
            )
        };
        let number = |field| object.get(field).and_then(serde_json::Value::as_u64);
        let char_range = number("start_char_index")
            .zip(number("end_char_index"))
            .is_some_and(|(start, end)| end >= start);
        let page_range = number("start_page_number")
            .zip(number("end_page_number"))
            .is_some_and(|(start, end)| start >= 1 && end >= start);
        let block_range = number("start_block_index")
            .zip(number("end_block_index"))
            .is_some_and(|(start, end)| end > start);
        let document = number("document_index").is_some()
            && nullable_string("document_title")
            && nullable_string("file_id");
        let valid = string("cited_text")
            && match object.get("type").and_then(serde_json::Value::as_str) {
                Some("char_location") => document && char_range,
                Some("page_location") => document && page_range,
                Some("content_block_location") => document && block_range,
                Some("web_search_result_location") => {
                    string("encrypted_index")
                        && string("url")
                        && nullable_string("title")
                        && object
                            .get("title")
                            .and_then(serde_json::Value::as_str)
                            .is_none_or(|title| title.chars().count() <= 512)
                }
                Some("search_result_location") => {
                    number("search_result_index").is_some()
                        && string("source")
                        && nullable_string("title")
                        && block_range
                }
                _ => false,
            };
        if !valid {
            return Err(serde::de::Error::custom(
                "unsupported or malformed citation",
            ));
        }
        crate::conversation::native_search_history::native_encoded_len(
            &value,
            crate::request_validation::MAX_ENCODED_MESSAGES_REQUEST_BYTES,
        )
        .map_err(|_| serde::de::Error::custom("citation exceeds the retention limit"))?;
        Ok(Self(value))
    }
}

impl TextCitation {
    fn deserialize_list<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<WirePresence<Vec<Self>>, D::Error> {
        let citations = WirePresence::<Vec<Self>>::deserialize(deserializer)?;
        if let Some(values) = citations.as_ref() {
            if values.len() > crate::request_validation::MAX_MESSAGES_REQUEST_ITEMS {
                return Err(serde::de::Error::custom("citations exceed the item limit"));
            }
            crate::conversation::native_search_history::native_encoded_len(
                values,
                crate::request_validation::MAX_ENCODED_MESSAGES_REQUEST_BYTES,
            )
            .map_err(|_| serde::de::Error::custom("citations exceed the retention limit"))?;
        }
        Ok(citations)
    }
}

/// Content blocks used in both requests and responses
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
        citations: WirePresence<Vec<TextCitation>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: ImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        caller: Option<Caller>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        /// Provenance: fresh — spec L3898-3902 (GAP-B4 is_error on failed
        /// tool results). Wire invariant: emits `"is_error": true` or omits
        /// the field; never serializes `"is_error": false`.
        #[serde(default, skip_serializing_if = "is_false")]
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Thinking {
        thinking: String,
        /// The start block may omit the signature (the real API delivers it
        /// via `signature_delta`; xli's wire type carries no signature field
        /// at all), so a missing one parses as empty — same house pattern as
        /// the MW-2 R9 `id` leniency. A missing `thinking` stays fatal.
        #[serde(default)]
        signature: String,
    },
    /// Encrypted reasoning the model chose to redact: an opaque `data` blob, never plaintext.
    /// Parsed so a stream carrying one deserializes instead of failing the whole event parse; request-building and the sampler never construct one.
    RedactedThinking { data: String },
    /// The provider's own hosted-tool-search CALL (Messages wire, apex-xk51):
    /// `server_tool_use`. `id` is the provider-minted `srvtoolu_` handle (wire
    /// invariant 6 — echo verbatim, never rekey), `name` the server tool, and
    /// `input` the search parameters the model supplied. Parsed so a stream (and
    /// a non-stream response) carrying it deserializes instead of losing it; the
    /// stream transform decodes it onto the Discovery carrier, and request-building
    /// never constructs one.
    ServerToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        caller: Option<Caller>,
    },
    /// The provider's hosted-tool-search ANSWER (Messages wire, apex-xk51):
    /// `tool_search_tool_result`. `tool_use_id` pairs it to `server_tool_use.id`
    /// (the same `srvtoolu_` handle). `content` is the
    /// `tool_search_tool_search_result` OBJECT — NOT the block array
    /// [`ToolResultContent`] models — so it is kept as a raw value, not re-typed.
    ToolSearchToolResult {
        tool_use_id: String,
        content: serde_json::Value,
    },
    /// The harness-SENT transcript block (Messages wire, N-4):
    /// `tool_reference`. Carries the FLAT `<namespace>__<name>` (A-16) of a
    /// materialised client tool, inside a `tool_result` content array. EXACTLY
    /// two keys — `type` and `tool_name`; no schema, no text, no `tool_use_id`
    /// (spec R-4.6). It is a REQUEST/transcript block: the provider never mints
    /// a `tool_reference` block in a RESPONSE (spec G-30: 0 in responses), but
    /// it must still parse (the R4 round-trip deserialises it). The encoder
    /// (apex-waj.36) constructs it; the stream transform opens it inert.
    #[serde(rename = "tool_reference")]
    ToolReference { tool_name: String },
    /// A content block kind this build does not model (R1 forward-compat).
    /// Stream-decode ONLY: the `MessageStreamEvent` parse site maps an unknown
    /// `content_block` kind to this variant so the stream transform opens a
    /// swallowed phantom block (spec D3) instead of failing the frame — which
    /// would poison the block's later delta/stop into the fatal unopened-index
    /// classes (spec G3). `kind` carries the verbatim wire `type` string for
    /// logging. Never constructed on the request side or by the non-stream
    /// `MessagesResponse` parse (its `Deserialize` impl stays strict over the
    /// eight known kinds above), and never produced on a serialization path.
    Unknown { kind: String },
}

impl<'de> Deserialize<'de> for ContentBlock {
    /// Strict over the eight known kinds: the `Unknown` variant is a
    /// stream-decode-only construct (see its doc), so neither the non-stream
    /// response parse nor any request-side parse may produce it. An unknown
    /// `type` or a known kind missing a required field is a fatal
    /// deserialization error at every call site except the `MessageStreamEvent`
    /// parse site, which maps unknown kinds to the phantom variant (R1/D3).
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Mirror of the known variants (kept in sync with the enum above):
        // the derive on the public enum cannot exclude the stream-only
        // `Unknown` variant from deserialization, so the strict parse runs
        // against this mirror.
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum StrictBlock {
            Text {
                text: String,
                #[serde(default, deserialize_with = "TextCitation::deserialize_list")]
                citations: WirePresence<Vec<TextCitation>>,
                cache_control: Option<CacheControl>,
            },
            Image {
                source: ImageSource,
                cache_control: Option<CacheControl>,
            },
            ToolUse {
                id: String,
                name: String,
                input: serde_json::Value,
                #[serde(default, deserialize_with = "Caller::deserialize_present")]
                caller: Option<Caller>,
                cache_control: Option<CacheControl>,
            },
            ToolResult {
                tool_use_id: String,
                content: ToolResultContent,
                #[serde(default)]
                is_error: bool,
                cache_control: Option<CacheControl>,
            },
            Thinking {
                thinking: String,
                #[serde(default)]
                signature: String,
            },
            RedactedThinking {
                data: String,
            },
            // The two Messages-wire discovery kinds (apex-xk51) join the strict
            // set, so BOTH the non-stream response parse and the stream start
            // parse produce the typed variants instead of the phantom.
            ServerToolUse {
                id: String,
                name: String,
                input: serde_json::Value,
                #[serde(default, deserialize_with = "Caller::deserialize_present")]
                caller: Option<Caller>,
            },
            ToolSearchToolResult {
                tool_use_id: String,
                content: serde_json::Value,
            },
            // N-4: the harness-SENT `tool_reference` block joins the strict
            // set so the R4 round-trip deserialises it (the provider never
            // mints it in a response, but it is a request/transcript block).
            ToolReference { tool_name: String },
        }
        let block = StrictBlock::deserialize(deserializer)?;
        Ok(match block {
            StrictBlock::Text {
                text,
                citations,
                cache_control,
            } => ContentBlock::Text {
                text,
                citations,
                cache_control,
            },
            StrictBlock::Image {
                source,
                cache_control,
            } => ContentBlock::Image {
                source,
                cache_control,
            },
            StrictBlock::ToolUse {
                id,
                name,
                input,
                caller,
                cache_control,
            } => ContentBlock::ToolUse {
                id,
                name,
                input,
                caller,
                cache_control,
            },
            StrictBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                cache_control,
            } => ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                cache_control,
            },
            StrictBlock::Thinking {
                thinking,
                signature,
            } => ContentBlock::Thinking {
                thinking,
                signature,
            },
            StrictBlock::RedactedThinking { data } => ContentBlock::RedactedThinking { data },
            StrictBlock::ServerToolUse {
                id,
                name,
                input,
                caller,
            } => ContentBlock::ServerToolUse {
                id,
                name,
                input,
                caller,
            },
            StrictBlock::ToolSearchToolResult {
                tool_use_id,
                content,
            } => ContentBlock::ToolSearchToolResult {
                tool_use_id,
                content,
            },
            StrictBlock::ToolReference { tool_name } => {
                ContentBlock::ToolReference { tool_name }
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImageSource {
    Base64 { media_type: String, data: String },
    Url { url: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

/// Tool definition (Anthropic Messages API format)
/// A `tools[]` entry: the flat custom tool (today's wire shape, byte-identical)
/// or a dated server-tool member (GA union L1442–3044 + BETA mcp_toolset).
/// Untagged: the Custom variant serializes exactly as the pre-cut flat struct;
/// the Server variant carries its `type` tag (MSGW F1, apex-ayl.115).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolParam {
    Custom(ToolCustom),
    Server(ToolServer),
}

/// The pre-cut flat custom tool, renamed (fields unchanged, incl. F5's tail
/// `cache_control`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCustom {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
    /// Per-tool cache breakpoint (docs: CacheControlEphemeral on the tool entry; tools hash into
    /// the prefix earlier than system). Set by the producer ONLY for the last tool when the row
    /// opts in via `tools_cache_breakpoint = "last"` (§3.5) — spends the free 4th marker slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
    /// Hosted-tool-search materialisation marker (N-4, spec R-1.6): `Some(true)`
    /// on a materialised client tool, `None` on a static entry. A static entry
    /// (`None`) serialises NO `defer_loading` key at all — emitting
    /// `"defer_loading": false` on a static entry is a donor divergence (R-1.6
    /// is SHOULD, not MUST: G-17 `P2-plain` is 200 without it). The encoder
    /// (apex-waj.36) is what later sets `Some(true)` on materialised entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
}

/// Dated server-tool members (docs GA create.md L1442–3044 + BETA
/// mcp_toolset). Internally tagged on `type`; 18 of the 21 members carry the
/// fixed docs `name` literal; the 3 nameless (browser/computer toolset,
/// mcp_toolset) have NO `name` field (FIX-PASS 1 R1). Field transcription
/// from the pinned `948d49c` docs snapshot (SDD §2.1/§3.1): every
/// docs-listed non-required field is `Option<…>` + skip-when-None;
/// Value-passthrough fields (`input_examples`/`citations`/`url_sources`/
/// `configs`) stay `serde_json::Value` until the future-knob lane types them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ToolServer {
    #[serde(rename = "bash_20250124")]
    Bash20250124 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_examples: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    #[serde(rename = "code_execution_20250522")]
    CodeExecution20250522 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    #[serde(rename = "code_execution_20250825")]
    CodeExecution20250825 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    #[serde(rename = "code_execution_20260120")]
    CodeExecution20260120 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    #[serde(rename = "code_execution_20260521")]
    CodeExecution20260521 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    /// Nameless member (docs GA :1673): type/cache_control/configs only.
    #[serde(rename = "browser_toolset_20260801")]
    BrowserToolset20260801 {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        configs: Option<serde_json::Value>,
    },
    #[serde(rename = "memory_20250818")]
    Memory20250818 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_examples: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    /// Nameless member (docs GA :2105): type/cache_control/configs only.
    #[serde(rename = "computer_toolset_20260801")]
    ComputerToolset20260801 {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        configs: Option<serde_json::Value>,
    },
    #[serde(rename = "text_editor_20250124")]
    TextEditor20250124 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_examples: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    #[serde(rename = "text_editor_20250429")]
    TextEditor20250429 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_examples: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    #[serde(rename = "text_editor_20250728")]
    TextEditor20250728 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_examples: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_characters: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    #[serde(rename = "web_search_20250305")]
    WebSearch20250305 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_location: Option<UserLocation>,
    },
    #[serde(rename = "web_fetch_20250910")]
    WebFetch20250910 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        citations: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_content_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url_sources: Option<serde_json::Value>,
    },
    #[serde(rename = "web_search_20260209")]
    WebSearch20260209 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_location: Option<UserLocation>,
    },
    #[serde(rename = "web_fetch_20260209")]
    WebFetch20260209 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        citations: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_content_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url_sources: Option<serde_json::Value>,
    },
    #[serde(rename = "web_fetch_20260309")]
    WebFetch20260309 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        citations: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_content_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url_sources: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        use_cache: Option<bool>,
    },
    #[serde(rename = "web_search_20260318")]
    WebSearch20260318 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_inclusion: Option<SearchResponseInclusion>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_location: Option<UserLocation>,
    },
    #[serde(rename = "web_fetch_20260318")]
    WebFetch20260318 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_domains: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        citations: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_content_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_inclusion: Option<SearchResponseInclusion>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url_sources: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        use_cache: Option<bool>,
    },
    #[serde(rename = "tool_search_tool_bm25_20251119")]
    ToolSearchToolBm2520251119 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    #[serde(rename = "tool_search_tool_regex_20251119")]
    ToolSearchToolRegex20251119 {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_callers: Option<Vec<AllowedCaller>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
    },
    /// BETA member (docs BETA :4014) — nameless: `mcp_server_name` (required,
    /// producer-filled from the row's `mcp_toolset_server`; the config layer
    /// hard-refuses a bare selection) instead of a `name` literal.
    #[serde(rename = "mcp_toolset")]
    McpToolset {
        mcp_server_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        configs: Option<std::collections::BTreeMap<String, serde_json::Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_config: Option<serde_json::Value>,
    },
}

/// Caller of a server tool (docs shared shape): `direct` or a dated
/// code-execution type string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowedCaller {
    Direct,
    #[serde(rename = "code_execution_20250825")]
    CodeExecution20250825,
    #[serde(rename = "code_execution_20260120")]
    CodeExecution20260120,
    #[serde(rename = "code_execution_20260521")]
    CodeExecution20260521,
}

/// The user's approximate location (web_search `user_location`; docs: the
/// `type` member is the fixed literal `"approximate"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserLocation {
    pub r#type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
}

/// Whether the search results are included in the response
/// (web_search_20260318+ `response_inclusion`; docs: `full` | `excluded`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchResponseInclusion {
    Full,
    Excluded,
}

/// BETA `mcp_servers[]` wire entry (BETA create.md L1901+; docs: maxItems 20).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_configuration: Option<serde_json::Value>,
}

/// A config-declared MCP server (pre-wire form; the producer maps it to
/// [`McpServerParam`] with `r#type: "url"`). `JsonSchema`: the shell row
/// surface (`ConfigModelOverride`, `ModelsConfig`) carries this type and
/// derives `JsonSchema` for the committed config schema artifact.
/// `PartialEq`: the shell 47b resolver replays the row value through
/// `debug_assert_eq!` (compile-forced, MSGW F1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct McpServerDecl {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_configuration: Option<serde_json::Value>,
}

/// Total string→variant map over the 21 known type strings (the config
/// layer validates against the same whitelist). Default member forms:
/// `{type, name}` for the 18 named members; `{type}` only for the 2
/// nameless GA toolsets (mcp_toolset carries the empty producer-filled
/// `mcp_server_name` placeholder — the config layer hard-refuses a bare
/// selection upstream, so the placeholder never reaches the wire).
pub fn server_tool_from_type(t: &str) -> Option<ToolServer> {
    use ToolServer::*;
    Some(match t {
        "bash_20250124" => Bash20250124 {
            name: "bash".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
        },
        "code_execution_20250522" => CodeExecution20250522 {
            name: "code_execution".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            strict: None,
        },
        "code_execution_20250825" => CodeExecution20250825 {
            name: "code_execution".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            strict: None,
        },
        "code_execution_20260120" => CodeExecution20260120 {
            name: "code_execution".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            strict: None,
        },
        "code_execution_20260521" => CodeExecution20260521 {
            name: "code_execution".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            strict: None,
        },
        "browser_toolset_20260801" => BrowserToolset20260801 {
            cache_control: None,
            configs: None,
        },
        "memory_20250818" => Memory20250818 {
            name: "memory".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
        },
        "computer_toolset_20260801" => ComputerToolset20260801 {
            cache_control: None,
            configs: None,
        },
        "text_editor_20250124" => TextEditor20250124 {
            name: "str_replace_editor".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
        },
        "text_editor_20250429" => TextEditor20250429 {
            name: "str_replace_based_edit_tool".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
        },
        "text_editor_20250728" => TextEditor20250728 {
            name: "str_replace_based_edit_tool".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            input_examples: None,
            max_characters: None,
            strict: None,
        },
        "web_search_20250305" => WebSearch20250305 {
            name: "web_search".to_owned(),
            allowed_callers: None,
            allowed_domains: None,
            blocked_domains: None,
            cache_control: None,
            defer_loading: None,
            max_uses: None,
            strict: None,
            user_location: None,
        },
        "web_fetch_20250910" => WebFetch20250910 {
            name: "web_fetch".to_owned(),
            allowed_callers: None,
            allowed_domains: None,
            blocked_domains: None,
            cache_control: None,
            citations: None,
            defer_loading: None,
            max_content_tokens: None,
            max_uses: None,
            strict: None,
            url_sources: None,
        },
        "web_search_20260209" => WebSearch20260209 {
            name: "web_search".to_owned(),
            allowed_callers: None,
            allowed_domains: None,
            blocked_domains: None,
            cache_control: None,
            defer_loading: None,
            max_uses: None,
            strict: None,
            user_location: None,
        },
        "web_fetch_20260209" => WebFetch20260209 {
            name: "web_fetch".to_owned(),
            allowed_callers: None,
            allowed_domains: None,
            blocked_domains: None,
            cache_control: None,
            citations: None,
            defer_loading: None,
            max_content_tokens: None,
            max_uses: None,
            strict: None,
            url_sources: None,
        },
        "web_fetch_20260309" => WebFetch20260309 {
            name: "web_fetch".to_owned(),
            allowed_callers: None,
            allowed_domains: None,
            blocked_domains: None,
            cache_control: None,
            citations: None,
            defer_loading: None,
            max_content_tokens: None,
            max_uses: None,
            strict: None,
            url_sources: None,
            use_cache: None,
        },
        "web_search_20260318" => WebSearch20260318 {
            name: "web_search".to_owned(),
            allowed_callers: None,
            allowed_domains: None,
            blocked_domains: None,
            cache_control: None,
            defer_loading: None,
            max_uses: None,
            response_inclusion: None,
            strict: None,
            user_location: None,
        },
        "web_fetch_20260318" => WebFetch20260318 {
            name: "web_fetch".to_owned(),
            allowed_callers: None,
            allowed_domains: None,
            blocked_domains: None,
            cache_control: None,
            citations: None,
            defer_loading: None,
            max_content_tokens: None,
            max_uses: None,
            response_inclusion: None,
            strict: None,
            url_sources: None,
            use_cache: None,
        },
        "tool_search_tool_bm25_20251119" => ToolSearchToolBm2520251119 {
            name: "tool_search_tool_bm25".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            strict: None,
        },
        "tool_search_tool_regex_20251119" => ToolSearchToolRegex20251119 {
            name: "tool_search_tool_regex".to_owned(),
            allowed_callers: None,
            cache_control: None,
            defer_loading: None,
            strict: None,
        },
        "mcp_toolset" => McpToolset {
            mcp_server_name: String::new(),
            cache_control: None,
            configs: None,
            default_config: None,
        },
        _ => return None,
    })
}

/// Tool choice (Anthropic Messages API format, GA create.md L1328–1376).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoiceParam {
    Auto {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    Any {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    Tool {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    /// GA `{"type":"none"}` — the model may not use tools (docs L1372–1376; no dptu member on this variant).
    None,
}

/// Three modes per the Anthropic Messages API: Adaptive: 4.6+ models, API decides budget; Enabled: 4.0-4.5 models,
/// explicit budget_tokens; Disabled: pre-thinking models or thinking_budget=0.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplay {
    Omitted,
    Summarized,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThinkingConfig {
    Enabled {
        budget_tokens: u32,
    },
    Adaptive {
        // Newer thinking-capable models omit thinking content unless display = "summarized".
        // Older models ignore this field; skipping `None` keeps the old wire shape
        #[serde(
            default,
            deserialize_with = "crate::serde_helpers::rejecting_null",
            skip_serializing_if = "Option::is_none"
        )]
        display: Option<ThinkingDisplay>,
    },
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metadata {
    /// Spec A0 (L92-99): optional-AND-nullable — Omitted/Null/Value never collapse.
    #[serde(default, skip_serializing_if = "RequestPresence::is_absent")]
    pub user_id: RequestPresence<String>,
}

// ============================================================================
// Response Types
// ============================================================================

/// Non-streaming response from POST /v1/messages
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessagesResponse {
    /// Compatibility metadata only: some providers omit the response id on
    /// `message_start`, so a missing id parses as empty (""), never as an
    /// error. `tool_use` ids stay required — they are semantic.
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type")]
    pub r#type: String, // "message"
    pub role: String, // "assistant"
    pub content: Vec<ContentBlock>,
    pub model: String,
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub stop_reason: WirePresence<StopReason>,
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub stop_sequence: WirePresence<String>,
    pub usage: MessagesUsage,
    /// Spec A0 L107 (Q6): required-nullable — Missing/Null/Value never collapse; the delta rule is retain-on-omission/null (§4.3).
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub container: WirePresence<serde_json::Value>,
    /// Spec A0 L108 (Q7): required-nullable — preserved in the start event; the terminal delta REPLACES this field, never overlays it (L110, Q9).
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub stop_details: WirePresence<StopDetails>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    ToolUse,
    StopSequence,
    Refusal,
    PauseTurn,
    ModelContextWindowExceeded,
    /// Catch-all so a new server-side stop reason never fails the terminal `message_delta` parse and discards an already-streamed response.
    /// Preserves the wire string for logging and faithful re-serialization.
    /// Must stay the LAST variant: serde tries the tagged variants above first.
    #[serde(untagged)]
    Unknown(String),
}

impl StopReason {
    /// The verbatim wire string, derived from the serde `snake_case` renames so it cannot drift from the wire contract.
    /// `Unknown` yields its inner string unchanged.
    pub fn wire_str(&self) -> String {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::String(s)) => s,
            other => {
                debug_assert!(
                    false,
                    "StopReason must serialize to a string, got {other:?}"
                );
                "end_turn".to_string()
            }
        }
    }
}

/// Breakdown of output tokens by category (wire shape: pin
/// wirejig/refs/anthropic@d3d5028 spec/src/resources/messages/messages.ts:1290).
/// `output_tokens` remains the authoritative total; this is a read-only
/// decomposition for observability.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputTokensDetails {
    /// Output tokens the model generated as internal reasoning (thinking).
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub thinking_tokens: WirePresence<u32>,
}

/// Breakdown of cached input tokens by TTL (pin
/// wirejig/refs/anthropic@d3d5028 spec/src/resources/messages/messages.ts:310-321).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheCreation {
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub ephemeral_5m_input_tokens: WirePresence<u32>,
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub ephemeral_1h_input_tokens: WirePresence<u32>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct MessagesUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    /// Spec A0 L109 (Q8): required-nullable — preserve Missing/Null/Value independently (was bare u32+default: missing→0 AND null→error, second collapse class).
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub cache_creation_input_tokens: WirePresence<u32>,
    /// Spec A0 L109 (Q8): required-nullable — preserve Missing/Null/Value independently (was bare u32+default: missing→0 AND null→error, second collapse class).
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub cache_read_input_tokens: WirePresence<u32>,
    /// Spec A0 L109 (Q8): required-nullable — preserve Missing/Null/Value independently (pin messages.ts:2423; present on proxy responses carrying a thinking decomposition).
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub output_tokens_details: WirePresence<OutputTokensDetails>,
    /// Spec A0 L109 (Q8) + L4257: required-nullable, start-only — not a delta field; retains its exact start state (pin messages.ts:2388).
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub cache_creation: WirePresence<CacheCreation>,
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub server_tool_use: WirePresence<ServerToolUsage>,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ServerToolUsage {
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub web_search_requests: WirePresence<u64>,
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub web_fetch_requests: WirePresence<u64>,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl std::fmt::Debug for ServerToolUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerToolUsage").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for MessagesUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessagesUsage")
            .field("input_tokens", &self.input_tokens)
            .field("output_tokens", &self.output_tokens)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for MessageDeltaUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageDeltaUsage")
            .field("output_tokens", &self.output_tokens)
            .finish_non_exhaustive()
    }
}

// ============================================================================
// Streaming Event Types
// ============================================================================

/// Top-level streaming event (SSE `type` field determines variant)
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageStreamEvent {
    MessageStart {
        message: MessagesResponse,
    },
    MessageDelta {
        delta: MessageDeltaBody,
        usage: MessageDeltaUsage,
    },
    MessageStop,
    ContentBlockStart {
        index: u32,
        content_block: ContentBlock,
    },
    ContentBlockDelta {
        index: u32,
        delta: StreamDelta,
    },
    ContentBlockStop {
        index: u32,
    },
    Ping,
    Error {
        error: StreamError,
    },
}

/// Wire tag strings of the known top-level event types (serde `snake_case`
/// renames of the variants above). A payload carrying any other tag is an
/// unknown event type: the R1 table maps it to `Ping` (liveness,
/// forward-compat, never fatal).
const KNOWN_EVENT_TAGS: &[&str] = &[
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "ping",
    "error",
];

/// Wire tag strings of the known `content_block` kinds (serde `snake_case`
/// renames of the `ContentBlock` variants). An unknown kind keeps the
/// `content_block_start` event and maps the block to the phantom
/// `ContentBlock::Unknown` variant (R1/D3). The two Messages-wire discovery
/// kinds are KNOWN (apex-xk51): they strict-parse to their typed variants so
/// the stream transform can decode them onto the Discovery carrier rather than
/// opening-and-swallowing a phantom.
const KNOWN_BLOCK_KINDS: &[&str] = &[
    "text",
    "image",
    "tool_use",
    "tool_result",
    "thinking",
    "redacted_thinking",
    "server_tool_use",
    "tool_search_tool_result",
];

/// Wire tag strings of the known `StreamDelta` subtypes (serde `snake_case`
/// renames of its variants). An unknown subtype maps the whole
/// `content_block_delta` event to `Ping` (R1).
const KNOWN_DELTA_SUBTYPES: &[&str] = &[
    "text_delta",
    "input_json_delta",
    "thinking_delta",
    "signature_delta",
    "citations_delta",
];

impl<'de> Deserialize<'de> for MessageStreamEvent {
    /// Reject unclassified event, block and delta tags.
    /// Known shapes remain strict; only documented Ping is liveness-only.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Stage 1: capture the wire tag plus the remaining payload fields, so
        // the known-vs-unknown decision happens BEFORE any strict variant
        // parse (an unknown tag must never surface as a fatal serde error).
        #[derive(Deserialize)]
        struct EventProbe {
            #[serde(rename = "type")]
            tag: String,
            #[serde(flatten)]
            fields: serde_json::Map<String, serde_json::Value>,
        }
        let EventProbe { tag, fields } = EventProbe::deserialize(deserializer)?;

        if !KNOWN_EVENT_TAGS.contains(&tag.as_str()) {
            let tag = tag.chars().take(128).collect::<String>();
            return Err(serde::de::Error::custom(format!(
                "unsupported Messages event type {tag:?}"
            )));
        }

        // Stage 2: known tag — strict-parse the variant payload.
        let mut payload = fields;
        payload.insert("type".to_owned(), serde_json::Value::String(tag));
        let value = serde_json::Value::Object(payload);

        #[derive(Deserialize)]
        struct MessageStartWire {
            message: MessagesResponse,
        }
        #[derive(Deserialize)]
        struct MessageDeltaWire {
            delta: MessageDeltaBody,
            usage: MessageDeltaUsage,
        }
        #[derive(Deserialize)]
        struct ContentBlockStartWire {
            index: u32,
            content_block: serde_json::Value,
        }
        #[derive(Deserialize)]
        struct ContentBlockDeltaWire {
            index: u32,
            delta: serde_json::Value,
        }
        #[derive(Deserialize)]
        struct ContentBlockStopWire {
            index: u32,
        }
        #[derive(Deserialize)]
        struct ErrorWire {
            error: StreamError,
        }

        match value.as_str_tag() {
            "message_start" => {
                let MessageStartWire { message } =
                    serde::Deserialize::deserialize(value).map_err(serde::de::Error::custom)?;
                Ok(MessageStreamEvent::MessageStart { message })
            }
            "message_delta" => {
                let MessageDeltaWire { delta, usage } =
                    serde::Deserialize::deserialize(value).map_err(serde::de::Error::custom)?;
                Ok(MessageStreamEvent::MessageDelta { delta, usage })
            }
            "message_stop" => Ok(MessageStreamEvent::MessageStop),
            "content_block_start" => {
                let ContentBlockStartWire {
                    index,
                    content_block,
                } = serde::Deserialize::deserialize(value).map_err(serde::de::Error::custom)?;
                let kind = content_block
                    .get("type")
                    .and_then(serde_json::Value::as_str);
                let content_block = if KNOWN_BLOCK_KINDS.contains(&kind.unwrap_or_default()) {
                    // Known kind: strict (a known shape missing a required
                    // field stays fatal — wire corruption must not be hidden).
                    serde::Deserialize::deserialize(content_block)
                        .map_err(serde::de::Error::custom)?
                } else {
                    let kind = kind
                        .unwrap_or_default()
                        .chars()
                        .take(128)
                        .collect::<String>();
                    return Err(serde::de::Error::custom(format!(
                        "unsupported Messages block kind {kind:?}"
                    )));
                };
                Ok(MessageStreamEvent::ContentBlockStart {
                    index,
                    content_block,
                })
            }
            "content_block_delta" => {
                let ContentBlockDeltaWire { index, delta } =
                    serde::Deserialize::deserialize(value).map_err(serde::de::Error::custom)?;
                let subtype = delta.get("type").and_then(serde_json::Value::as_str);
                if !KNOWN_DELTA_SUBTYPES.contains(&subtype.unwrap_or_default()) {
                    let subtype = subtype
                        .unwrap_or_default()
                        .chars()
                        .take(128)
                        .collect::<String>();
                    return Err(serde::de::Error::custom(format!(
                        "unsupported Messages delta subtype {subtype:?}"
                    )));
                }
                // Known subtype: strict (wrong-typed/missing fields stay fatal).
                let delta =
                    serde::Deserialize::deserialize(delta).map_err(serde::de::Error::custom)?;
                Ok(MessageStreamEvent::ContentBlockDelta { index, delta })
            }
            "content_block_stop" => {
                let ContentBlockStopWire { index } =
                    serde::Deserialize::deserialize(value).map_err(serde::de::Error::custom)?;
                Ok(MessageStreamEvent::ContentBlockStop { index })
            }
            "ping" => Ok(MessageStreamEvent::Ping),
            "error" => {
                let ErrorWire { error } =
                    serde::Deserialize::deserialize(value).map_err(serde::de::Error::custom)?;
                Ok(MessageStreamEvent::Error { error })
            }
            // Unreachable: KNOWN_EVENT_TAGS is the exact tag set above.
            other => Err(serde::de::Error::custom(format!(
                "unhandled known event tag {other:?}"
            ))),
        }
    }
}

/// Helper for the match dispatch: the re-attached `type` field.
trait StrTag {
    fn as_str_tag(&self) -> &str;
}
impl StrTag for serde_json::Value {
    fn as_str_tag(&self) -> &str {
        self.get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDeltaBody {
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub stop_reason: WirePresence<StopReason>,
    /// Exact terminal stop-sequence presence; missing and null stay distinct.
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub stop_sequence: WirePresence<String>,
    /// Spec A0 L110 (Q9): terminal replacement — Missing → missing completed field, Null → explicit null, Value → that value; none retains the start value.
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub stop_details: WirePresence<StopDetails>,
    /// Spec A0 L105 (Q4): omission and null retain the start container; a non-null value replaces it.
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub container: WirePresence<serde_json::Value>,
}

/// Complete bounded stop metadata; nested presence is preserved independently.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct StopDetails {
    #[serde(
        rename = "type",
        default,
        skip_serializing_if = "WirePresence::is_absent"
    )]
    pub r#type: WirePresence<String>,
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub category: WirePresence<String>,
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub explanation: WirePresence<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl std::fmt::Debug for StopDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopDetails").finish_non_exhaustive()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct MessageDeltaUsage {
    pub output_tokens: u32,
    /// Spec A0 L104 (Q3): accept omission and explicit null and retain the corresponding `message_start` value; a present non-null value replaces it.
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub input_tokens: WirePresence<u32>,
    /// Spec A0 L104 (Q3): accept omission and explicit null and retain the corresponding `message_start` value; a present non-null value replaces it.
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub cache_read_input_tokens: WirePresence<u32>,
    /// Spec A0 L104 (Q3): accept omission and explicit null and retain the corresponding `message_start` value; a present non-null value replaces it.
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub cache_creation_input_tokens: WirePresence<u32>,
    /// Spec A0 L104 (Q3): accept omission and explicit null and retain the corresponding `message_start` value; a present non-null value replaces it (pin messages.ts:2423; terminal-delta thinking decomposition).
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub output_tokens_details: WirePresence<OutputTokensDetails>,
    #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
    pub server_tool_use: WirePresence<ServerToolUsage>,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Content delta within a content_block_delta event
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamDelta {
    TextDelta { text: String },
    InputJsonDelta { partial_json: String },
    ThinkingDelta {
        thinking: String,
        // Beta progress hint; usage remains authoritative.
        #[serde(default, skip_serializing_if = "WirePresence::is_absent")]
        estimated_tokens: WirePresence<serde_json::Number>,
    },
    SignatureDelta { signature: String },
    CitationsDelta { citation: TextCitation },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamError {
    #[serde(rename = "type")]
    pub r#type: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ANTHROPIC-WIRE-1 (cut 3, probes S1/P2 2026-09-15): the wire
    /// `cache_control.ttl` extension. The default 5m tier serializes NO ttl
    /// field (byte-identical to the pre-cut wire), "1h" emits exactly
    /// `{"type":"ephemeral","ttl":"1h"}`, and absent/unknown tiers map to
    /// the 5m default at the config boundary (`cache_control_ttl`).
    #[test]
    fn cache_control_ttl_serialization_and_parse() {
        let json = serde_json::to_value(CacheControl::ephemeral()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "type": "ephemeral" }),
            "the default tier must serialize no ttl key"
        );
        let json = serde_json::to_value(CacheControl::ephemeral_with_ttl("1h")).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
        );

        let parsed: CacheControl = serde_json::from_str(r#"{"type":"ephemeral"}"#).unwrap();
        assert_eq!(parsed.ttl, None, "absent ttl must parse to None");
        let parsed: CacheControl =
            serde_json::from_str(r#"{"type":"ephemeral","ttl":"1h"}"#).unwrap();
        assert_eq!(parsed.ttl.as_deref(), Some("1h"));

        assert_eq!(cache_control_ttl(Some("1h")), Some("1h"));
        assert_eq!(cache_control_ttl(Some("5m")), None);
        assert_eq!(cache_control_ttl(None), None);
        assert_eq!(
            cache_control_ttl(Some("7d")),
            None,
            "an unknown tier falls back to the wire default; the config layer warns"
        );
    }

    #[test]
    fn stop_reason_deserializes_all_known_values_and_catches_unknown() {
        let parse = |raw: &str| -> StopReason {
            serde_json::from_str(&format!("\"{raw}\""))
                .unwrap_or_else(|e| panic!("stop_reason {raw:?} must parse: {e}"))
        };
        assert!(matches!(parse("end_turn"), StopReason::EndTurn));
        assert!(matches!(parse("max_tokens"), StopReason::MaxTokens));
        assert!(matches!(parse("tool_use"), StopReason::ToolUse));
        assert!(matches!(parse("stop_sequence"), StopReason::StopSequence));
        assert!(matches!(parse("refusal"), StopReason::Refusal));
        assert!(matches!(parse("pause_turn"), StopReason::PauseTurn));
        assert!(matches!(
            parse("model_context_window_exceeded"),
            StopReason::ModelContextWindowExceeded
        ));
        match parse("some_future_stop_reason") {
            StopReason::Unknown(s) => assert_eq!(s, "some_future_stop_reason"),
            other => panic!("unknown value must preserve the wire string, got {other:?}"),
        }

        // wire_str is the inverse: known variants round-trip through the serde renames, Unknown yields its inner string unchanged
        assert_eq!(StopReason::MaxTokens.wire_str(), "max_tokens");
        assert_eq!(
            StopReason::ModelContextWindowExceeded.wire_str(),
            "model_context_window_exceeded"
        );
        assert_eq!(
            StopReason::Unknown("some_future_stop_reason".to_string()).wire_str(),
            "some_future_stop_reason"
        );
        assert_eq!(
            serde_json::to_string(&StopReason::Unknown("some_future_stop_reason".into())).unwrap(),
            "\"some_future_stop_reason\"",
            "catch-all must re-serialize the wire string faithfully"
        );
        // The catch-all must also work through the Option<StopReason> field it is parsed from in production
        let delta: MessageDeltaBody =
            serde_json::from_str(r#"{"stop_reason":"mystery_reason"}"#).unwrap();
        match delta.stop_reason.as_ref() {
            Some(StopReason::Unknown(s)) => assert_eq!(s, "mystery_reason"),
            other => panic!("expected Unknown through Option, got {other:?}"),
        }
    }

    /// The terminal `message_delta` of a refusal-terminated stream must parse.
    /// The fixture is a full event because the internally-tagged `MessageStreamEvent` wrapper is the production parse site.
    #[test]
    fn message_delta_with_refusal_stop_reason_parses() {
        let event: MessageStreamEvent = serde_json::from_str(
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":5,"input_tokens":10}}"#,
        )
        .expect("refusal message_delta must deserialize");
        match event {
            MessageStreamEvent::MessageDelta { delta, usage } => {
                assert!(matches!(
                    delta.stop_reason.as_ref(),
                    Some(StopReason::Refusal)
                ));
                assert!(
                    delta.stop_details.is_missing(),
                    "no stop_details on the wire"
                );
                assert_eq!(usage.output_tokens, 5);
            }
            other => panic!("expected MessageDelta, got {other:?}"),
        }
    }

    /// A refusal `message_delta` carrying `stop_details` (as emitted by
    /// Anthropic ToS auto-refusals) must parse and preserve the explanation,
    /// and unknown keys inside `stop_details` must not fail the parse.
    #[test]
    fn message_delta_with_refusal_stop_details_parses() {
        let event: MessageStreamEvent = serde_json::from_str(
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_sequence":null,"stop_details":{"type":"refusal","category":"frontier_llm","explanation":"This request was blocked.","future_key":42}},"usage":{"output_tokens":0}}"#,
        )
        .expect("refusal message_delta with stop_details must deserialize");
        match event {
            MessageStreamEvent::MessageDelta { delta, .. } => {
                assert!(matches!(
                    delta.stop_reason.as_ref(),
                    Some(StopReason::Refusal)
                ));
                let details = delta
                    .stop_details
                    .as_ref()
                    .expect("stop_details must be captured");
                assert_eq!(details.r#type.as_ref().map(String::as_str), Some("refusal"));
                assert_eq!(
                    details.category.as_ref().map(String::as_str),
                    Some("frontier_llm")
                );
                assert_eq!(
                    details.explanation.as_ref().map(String::as_str),
                    Some("This request was blocked.")
                );
            }
            other => panic!("expected MessageDelta, got {other:?}"),
        }
    }

    /// A `stop_sequence`-terminated `message_delta` must parse and preserve the matched string.
    /// Consumers echo it on the Messages API `message.stop_sequence`.
    #[test]
    fn message_delta_captures_matched_stop_sequence() {
        let event: MessageStreamEvent = serde_json::from_str(
            r#"{"type":"message_delta","delta":{"stop_reason":"stop_sequence","stop_sequence":"END"},"usage":{"output_tokens":7}}"#,
        )
        .expect("stop_sequence message_delta must deserialize");
        match event {
            MessageStreamEvent::MessageDelta { delta, .. } => {
                assert!(matches!(
                    delta.stop_reason.as_ref(),
                    Some(StopReason::StopSequence)
                ));
                assert_eq!(
                    delta.stop_sequence.as_ref().map(String::as_str),
                    Some("END")
                );
            }
            other => panic!("expected MessageDelta, got {other:?}"),
        }

        // Absent `stop_sequence` stays `None` and never fails the parse.
        let event: MessageStreamEvent = serde_json::from_str(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
        )
        .expect("end_turn message_delta must deserialize");
        match event {
            MessageStreamEvent::MessageDelta { delta, .. } => {
                assert_eq!(delta.stop_sequence.as_ref(), None);
            }
            other => panic!("expected MessageDelta, got {other:?}"),
        }
    }

    /// A `redacted_thinking` content block must deserialize into the dedicated variant, preserving the opaque `data`.
    /// Failing the whole `content_block_start` parse would discard an already-streamed response.
    #[test]
    fn redacted_thinking_content_block_parses() {
        let event: MessageStreamEvent = serde_json::from_str(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"EvwBCkgY...opaque"}}"#,
        )
        .expect("redacted_thinking content_block_start must deserialize");
        match event {
            MessageStreamEvent::ContentBlockStart { content_block, .. } => match content_block {
                ContentBlock::RedactedThinking { data } => {
                    assert_eq!(data, "EvwBCkgY...opaque");
                }
                other => panic!("expected RedactedThinking, got {other:?}"),
            },
            other => panic!("expected ContentBlockStart, got {other:?}"),
        }

        // Round-trips to Claude's wire shape.
        let json =
            serde_json::to_value(ContentBlock::RedactedThinking { data: "abc".into() }).unwrap();
        assert_eq!(
            json.get("type"),
            Some(&serde_json::json!("redacted_thinking"))
        );
        assert_eq!(json.get("data"), Some(&serde_json::json!("abc")));
    }

    #[test]
    fn output_format_json_schema_wire_shape() {
        let fmt = OutputFormat::JsonSchema {
            schema: serde_json::json!({"type": "object", "properties": {"x": {"type": "string"}}}),
        };
        let json = serde_json::to_value(&fmt).unwrap();
        assert_eq!(json.get("type"), Some(&serde_json::json!("json_schema")));
        assert_eq!(
            json.get("schema").and_then(|s| s.get("type")),
            Some(&serde_json::json!("object"))
        );
        assert!(json.get("name").is_none());

        let config = OutputConfig {
            effort: RequestPresence::omitted(),
            format: RequestPresence::value(fmt),
        };
        let json = serde_json::to_value(&config).unwrap();
        assert!(
            json.get("effort").is_none(),
            "effort Omitted state emits no member"
        );
        assert_eq!(
            json.get("format").and_then(|f| f.get("type")),
            Some(&serde_json::json!("json_schema"))
        );
    }
    // ========================================================================
    // MW-2 R9 — response-id leniency
    // ========================================================================

    /// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampling-types/src/messages.rs :: message_start_accepts_missing_response_id (re-expressed; near-verbatim — same-shaped types: HY's `MessagesResponse.id` already carries `#[serde(default)]` at that file's line 217)
    /// A `message_start` without a response-level `id` is missing
    /// compatibility metadata, not a protocol error: the id defaults to
    /// empty and the event still parses.
    #[test]
    fn message_start_accepts_missing_response_id() {
        let event: MessageStreamEvent = serde_json::from_str(
            r#"{"type":"message_start","message":{"type":"message","role":"assistant","content":[],"model":"claude-sonnet-5","stop_reason":null,"usage":{"input_tokens":3,"output_tokens":0}}}"#,
        )
        .expect("a response-level id is optional compatibility metadata");

        match event {
            MessageStreamEvent::MessageStart { message } => {
                assert!(message.id.is_empty());
                assert_eq!(message.model, "claude-sonnet-5");
            }
            other => panic!("expected MessageStart, got {other:?}"),
        }
    }

    /// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampling-types/src/messages.rs :: message_start_still_requires_tool_call_ids (re-expressed; near-verbatim — same-shaped types)
    /// Response-level id leniency must not leak into `tool_use` ids: those
    /// are semantic (they pair calls with results) and stay required.
    #[test]
    fn message_start_still_requires_tool_call_ids() {
        let event = serde_json::from_str::<MessageStreamEvent>(
            r#"{"type":"message_start","message":{"type":"message","role":"assistant","content":[{"type":"tool_use","name":"read_file","input":{}}],"model":"claude-sonnet-5","stop_reason":null,"usage":{"input_tokens":3,"output_tokens":0}}}"#,
        );
        assert!(
            event.is_err(),
            "tool-use ids are semantic and must remain required"
        );
    }

    // ========================================================================
    // MW-2 R4 — usage detail fields
    // ========================================================================

    /// Fresh-written: R4's usage-detail deserialize (spec §4 fresh list) against the exact Q1 proxy usage shape (research-04 §4: `output_tokens_details{thinking_tokens}` + `cache_creation{ephemeral_5m/1h}`). Field names per wirejig/refs/anthropic@d3d5028 spec/src/resources/messages/messages.ts:1290 (OutputTokensDetails), :2423 (Usage.output_tokens_details), :310-321 (CacheCreation), :2388 (Usage.cache_creation).
    #[test]
    fn usage_deserializes_output_tokens_details_and_cache_creation() {
        let usage: MessagesUsage = serde_json::from_str(
            r#"{
                "input_tokens": 100,
                "output_tokens": 42,
                "cache_creation_input_tokens": 10,
                "cache_read_input_tokens": 5,
                "output_tokens_details": { "thinking_tokens": 31 },
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 8,
                    "ephemeral_1h_input_tokens": 2
                }
            }"#,
        )
        .expect("proxy usage shape with detail objects must parse");

        assert_eq!(
            usage.output_tokens_details.as_ref(),
            Some(&OutputTokensDetails {
                thinking_tokens: crate::presence::WirePresence::value(31)
            })
        );
        assert_eq!(
            usage.cache_creation.as_ref(),
            Some(&CacheCreation {
                ephemeral_5m_input_tokens: crate::presence::WirePresence::value(8),
                ephemeral_1h_input_tokens: crate::presence::WirePresence::value(2)
            })
        );
    }

    /// Fresh-written: the detail objects are absent on most proxy responses;
    /// absence must stay lenient (None) on both the response and the delta
    /// usage shapes.
    #[test]
    fn usage_detail_fields_default_to_none_when_absent() {
        let usage: MessagesUsage =
            serde_json::from_str(r#"{"input_tokens":1,"output_tokens":2}"#).unwrap();
        assert!(usage.output_tokens_details.is_missing());
        assert!(usage.cache_creation.is_missing());

        let delta: MessageDeltaUsage = serde_json::from_str(r#"{"output_tokens":7}"#).unwrap();
        assert!(delta.output_tokens_details.is_missing());
    }

    /// Fresh-written: the Q1 probe returned `thinking_tokens: 0` (claude-sonnet-5
    /// emitted no thinking block); zero must deserialize as PRESENT zero, not
    /// be conflated with an absent detail object.
    #[test]
    fn usage_zero_thinking_tokens_is_present_zero() {
        let usage: MessagesUsage = serde_json::from_str(
            r#"{"input_tokens":0,"output_tokens":1,"output_tokens_details":{"thinking_tokens":0}}"#,
        )
        .unwrap();
        assert_eq!(
            usage.output_tokens_details.as_ref(),
            Some(&OutputTokensDetails {
                thinking_tokens: crate::presence::WirePresence::value(0)
            })
        );
    }

    // ========================================================================
    // MW-3 R1 — SSE frame forward-compat (spec v1 R1 semantics table)
    //
    // Parse site: this `MessageStreamEvent` Deserialize impl is the single
    // production parse site (D2; client.rs decodes each SSE data payload
    // against it). The table: unknown top-level type -> Ping; unknown
    // content_block kind -> phantom-open (D3, R2); unknown delta subtype ->
    // Ping; known type missing a required field -> FATAL Serialization;
    // ping -> Ping; id-less message_start -> lenient (MW-2 R9 pin).
    // ========================================================================

    /// Unclassified event tags fail; known Ping remains liveness-only.
    #[test]
    fn unclassified_top_level_event_fails_while_ping_survives() {
        assert!(
            serde_json::from_str::<MessageStreamEvent>(r#"{"type":"citation","index":0}"#).is_err()
        );
        let ping: MessageStreamEvent = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
        assert!(matches!(ping, MessageStreamEvent::Ping));
        let stop: MessageStreamEvent = serde_json::from_str(r#"{"type":"message_stop"}"#).unwrap();
        assert!(matches!(stop, MessageStreamEvent::MessageStop));
        let wire = serde_json::json!({"type":"future_".to_owned() + &"x".repeat(10_000)});
        let error = serde_json::from_value::<MessageStreamEvent>(wire).unwrap_err();
        assert!(
            error.to_string().len() < 1024,
            "MSS_U5_UNKNOWN_TAG_PREVIEW_BOUND"
        );
    }

    /// Historical provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/client.rs :: decode_messages_sse_frame_skips_unknown_content_block_kinds (re-expressed, start half; grok deviates from HY's Ping mapping per the D3 phantom-open ruling: the unknown kind must open a swallowed phantom block, not disappear — otherwise its later delta/stop hit the fatal unopened-index classes (spec G3))
    /// Unknown or typeless block starts fail; known block shapes remain strict.
    #[test]
    fn unknown_content_block_kind_fails_explicitly() {
        assert!(serde_json::from_str::<MessageStreamEvent>(
            r#"{"type":"content_block_start","index":3,"content_block":{"type":"brand_new_block","id":"b1"}}"#,
        ).is_err());
        assert!(
            serde_json::from_str::<MessageStreamEvent>(
                r#"{"type":"content_block_start","index":0,"content_block":{"id":"b2"}}"#,
            )
            .is_err()
        );
        let known: MessageStreamEvent = serde_json::from_value(serde_json::json!({
            "type":"content_block_start","index":3,"content_block":{"type":"text","text":"known"}
        }))
        .unwrap();
        assert!(matches!(
            known,
            MessageStreamEvent::ContentBlockStart {
                index: 3,
                content_block: ContentBlock::Text { .. }
            }
        ));
        assert!(
            serde_json::from_value::<MessageStreamEvent>(serde_json::json!({
                "type":"content_block_start","index":3,"content_block":{"type":"text"}
            }))
            .is_err()
        );
    }

    /// Historical provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/client.rs :: decode_messages_sse_frame_skips_unknown_content_block_kinds (re-expressed, delta half; HY asserts Ping for an unknown delta subtype — same mapping on this wire)
    /// Unclassified delta subtypes fail; known delta shapes remain strict.
    #[test]
    fn unknown_delta_subtype_fails_explicitly() {
        assert!(serde_json::from_str::<MessageStreamEvent>(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"brand_new_delta","x":"y"}}"#,
        ).is_err());
        let known: MessageStreamEvent = serde_json::from_value(serde_json::json!({
            "type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"known"}
        }))
        .unwrap();
        assert!(matches!(
            known,
            MessageStreamEvent::ContentBlockDelta {
                index: 0,
                delta: StreamDelta::TextDelta { .. }
            }
        ));
        assert!(
            serde_json::from_value::<MessageStreamEvent>(serde_json::json!({
                "type":"content_block_delta","index":0,"delta":{"type":"text_delta"}
            }))
            .is_err()
        );
    }

    /// Provenance: none (56a CITATIONS-1 record pin).
    /// Plural citations_delta is the protocol spelling; singular citation_delta is not an alias.
    #[test]
    fn singular_citation_delta_fails_and_plural_citations_decode() {
        assert!(serde_json::from_str::<MessageStreamEvent>(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"citation_delta","x":"y"}}"#,
        ).is_err());
        let known: MessageStreamEvent = serde_json::from_value(serde_json::json!({
            "type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{
                "type":"web_search_result_location","cited_text":"known","encrypted_index":"opaque",
                "title":null,"url":"https://example.invalid/citation"}}
        }))
        .unwrap();
        assert!(matches!(
            known,
            MessageStreamEvent::ContentBlockDelta {
                index: 0,
                delta: StreamDelta::CitationsDelta { .. }
            }
        ));
    }

    /// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/client.rs :: decode_messages_sse_frame_keeps_malformed_known_events_strict (re-expressed; near-verbatim)
    /// Forward-compat must not hide wire corruption: a KNOWN event type
    /// missing a required field is a fatal deserialization error.
    #[test]
    fn malformed_known_event_missing_required_field_stays_fatal() {
        let event = serde_json::from_str::<MessageStreamEvent>(r#"{"type":"content_block_stop"}"#);
        assert!(
            event.is_err(),
            "a known type missing a required field must stay fatal"
        );
    }

    /// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/client.rs :: decode_messages_sse_frame_parses_ping_and_text_delta (re-expressed; near-verbatim)
    /// The two already-lenient rows: an explicit `ping` parses as Ping and a
    /// well-known `text_delta` parses as a ContentBlockDelta.
    #[test]
    fn ping_and_text_delta_parse() {
        assert!(matches!(
            serde_json::from_str::<MessageStreamEvent>(r#"{"type":"ping"}"#).unwrap(),
            MessageStreamEvent::Ping
        ));
        let event: MessageStreamEvent = serde_json::from_str(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        )
        .unwrap();
        assert!(
            matches!(event, MessageStreamEvent::ContentBlockDelta { .. }),
            "a well-known text_delta must parse as ContentBlockDelta, got {event:?}"
        );
    }

    /// Fresh-written: R7 row-18 wrong-type subcase at the serde level — a KNOWN
    /// delta subtype carrying a wrong-typed field is wire corruption, not an
    /// unknown shape: it must stay a fatal error (the R1 unknown-subtype -> Ping
    /// mapping must not swallow it).
    #[test]
    fn known_delta_subtype_with_wrong_typed_field_stays_fatal() {
        let event = serde_json::from_str::<MessageStreamEvent>(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":42}}"#,
        );
        assert!(
            event.is_err(),
            "a known subtype with a wrong-typed field must stay fatal, not map to Ping"
        );
    }

    /// Provenance: xli@3d4a08271e — codex-rs/codex-api/src/sse/messages_wire_types.rs :: Thinking wire variant (re-expressed pin: xli's wire type carries NO signature field and its parse test accepts `{"type":"thinking","thinking":"hmm"}`; the real API delivers the signature via `signature_delta`, so a start block omitting it is a legitimate wire shape, not corruption — same house pattern as the MW-2 R9 id leniency on `MessagesResponse`)
    /// A thinking `content_block_start` omitting `signature` must parse with
    /// an empty signature, never fail (wire-fidelity pin; RED-verified
    /// against the pre-fix strict type — the R4 fixture replays
    /// eq-03/eq-04/eq-16 demonstrate the same red at the stream site).
    #[test]
    fn thinking_block_start_without_signature_parses_empty() {
        let block: ContentBlock = serde_json::from_str(r#"{"type":"thinking","thinking":"hmm"}"#)
            .expect("a thinking start without signature is a real wire shape");
        match block {
            ContentBlock::Thinking {
                thinking,
                signature,
            } => {
                assert_eq!(thinking, "hmm");
                assert_eq!(signature, "");
            }
            other => panic!("expected Thinking, got {other:?}"),
        }
        // A KNOWN required field is still fatal (corruption stays fatal).
        let err = serde_json::from_str::<ContentBlock>(r#"{"type":"thinking"}"#);
        assert!(
            err.is_err(),
            "a thinking block missing `thinking` must stay fatal"
        );
    }

    /// Fresh-written: A5 no-diff guard for the R1 serde adaptation — the R1
    /// unknown-kind leniency lives at the STREAM parse site only. The
    /// non-stream `MessagesResponse` parse must stay strict: an unknown
    /// content block kind in a non-stream response is still a fatal error.
    #[test]
    fn non_stream_response_unknown_block_kind_stays_fatal() {
        let event = serde_json::from_str::<MessagesResponse>(
            r#"{"type":"message","role":"assistant","content":[{"type":"brand_new_block","id":"b1"}],"model":"claude-sonnet-5","stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}"#,
        );
        assert!(
            event.is_err(),
            "non-stream block-kind leniency would be an unscoped behavior change"
        );
    }

    /// R3 (apex-xk51): the non-streaming `MessagesResponse` STRICT parse gains
    /// the two provider-minted discovery kinds — it does NOT route them to the
    /// stream-decode-only `Unknown` phantom (that variant's doc forbids phantom
    /// here). A response carrying a `server_tool_use` and a
    /// `tool_search_tool_result` block parses into the TYPED variants instead
    /// of fataling.
    #[test]
    fn non_stream_response_decodes_discovery_block_kinds_typed() {
        let resp = serde_json::from_str::<MessagesResponse>(
            r#"{
                "type":"message","role":"assistant",
                "content":[
                    {"type":"text","text":"searching"},
                    {"type":"server_tool_use","id":"srvtoolu_r3","name":"tool_search_tool_bm25","input":{"query":"shipping eta"}},
                    {"type":"tool_search_tool_result","tool_use_id":"srvtoolu_r3","content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"lookup_shipping_eta"}]}}
                ],
                "model":"claude-sonnet-5","stop_reason":"tool_use",
                "usage":{"input_tokens":1,"output_tokens":1}
            }"#,
        )
        .expect("the strict non-stream parse must accept the two discovery kinds (R3)");

        assert_eq!(resp.content.len(), 3);
        match &resp.content[1] {
            ContentBlock::ServerToolUse {
                id,
                name,
                input,
                caller: _,
            } => {
                assert_eq!(id.as_str(), "srvtoolu_r3");
                assert_eq!(name.as_str(), "tool_search_tool_bm25");
                assert_eq!(*input, serde_json::json!({"query":"shipping eta"}));
            }
            other => panic!("expected ServerToolUse, got {other:?}"),
        }
        match &resp.content[2] {
            ContentBlock::ToolSearchToolResult {
                tool_use_id,
                content,
            } => {
                assert_eq!(tool_use_id.as_str(), "srvtoolu_r3");
                assert_eq!(
                    content.get("type").and_then(serde_json::Value::as_str),
                    Some("tool_search_tool_search_result")
                );
            }
            other => panic!("expected ToolSearchToolResult, got {other:?}"),
        }
    }

    /// N-4 (apex-waj.87, R4): the harness-SENT transcript block
    /// `tool_reference` (a materialised client-tool name carried inside a
    /// `tool_result` content array) round-trips through the wire types. The
    /// four donor names are inlined from CC5/req-002.json
    /// $.messages[3].content[0] (the fixture lives in the plans repo, not on
    /// this lane, so no filesystem path is hardcoded). R-4.6: each block is
    /// EXACTLY `{"type":"tool_reference","tool_name":…}` — two keys, in order;
    /// no schema, no text, no tool_use_id.
    #[test]
    fn tool_reference_block_round_trips_the_donor_names() {
        // (a) build + serialise: the content array is exactly the four donor
        // reference objects, in donor order, and nothing else.
        let donor_names: [&str; 4] = [
            "mcp__sem__sem_callers",
            "mcp__sem__sem_impact",
            "mcp__sem__sem_context",
            "mcp__code-graph__get_call_graph",
        ];
        let blocks: Vec<ContentBlock> = donor_names
            .iter()
            .map(|name| ContentBlock::ToolReference {
                tool_name: (*name).to_string(),
            })
            .collect();
        let tool_result = ContentBlock::ToolResult {
            tool_use_id: "toolu_vrtx_01LF8PjSdXuFPg3KNCgnxbqd".to_string(),
            content: ToolResultContent::Blocks(blocks),
            is_error: false,
            cache_control: None,
        };
        let json = serde_json::to_value(&tool_result).unwrap();
        let arr = json
            .get("content")
            .and_then(serde_json::Value::as_array)
            .expect("the tool_result content must serialise as the block array");
        assert_eq!(
            arr.len(),
            4,
            "the donor tool_result carries exactly four reference blocks"
        );
        for (i, name) in donor_names.iter().enumerate() {
            assert_eq!(
                arr[i],
                serde_json::json!({ "type": "tool_reference", "tool_name": name }),
                "block {i} must serialise to EXACTLY the two donor keys in order (R-4.6)"
            );
        }

        // (b) deserialise the same JSON back; the flat names round-trip.
        let back: ContentBlock = serde_json::from_value(json).unwrap();
        match back {
            ContentBlock::ToolResult {
                content: ToolResultContent::Blocks(blocks),
                ..
            } => {
                let names: Vec<&str> = blocks
                    .iter()
                    .map(|b| match b {
                        ContentBlock::ToolReference { tool_name } => tool_name.as_str(),
                        other => panic!("expected ToolReference, got {other:?}"),
                    })
                    .collect();
                let expected: Vec<&str> = donor_names.iter().copied().collect();
                assert_eq!(names, expected, "the donor names must round-trip");
            }
            other => panic!("expected a ToolResult back, got {other:?}"),
        }
    }

    /// N-4 (apex-waj.87, R5): `ToolCustom.defer_loading` is `Option<bool>` +
    /// `skip_serializing_if = "Option::is_none"` (spec R-1.6). A materialised
    /// entry (`Some(true)`) serialises `"defer_loading": true`; a static entry
    /// (`None`) serialises NO `defer_loading` key at all — emitting
    /// `"defer_loading": false` on a static entry is a donor divergence (R6.i).
    #[test]
    fn tool_custom_defer_loading_serialisation() {
        let schema = serde_json::json!({ "type": "object", "properties": {} });

        let materialised = ToolCustom {
            name: "mcp__code-graph__get_call_graph".to_string(),
            description: Some("get the call graph".to_string()),
            input_schema: schema.clone(),
            cache_control: None,
            defer_loading: Some(true),
        };
        let json = serde_json::to_value(&materialised).unwrap();
        assert_eq!(
            json.get("defer_loading"),
            Some(&serde_json::json!(true)),
            "a materialised entry must serialise defer_loading:true"
        );

        let static_tool = ToolCustom {
            name: "static_tool".to_string(),
            description: Some("a static tool".to_string()),
            input_schema: schema,
            cache_control: None,
            defer_loading: None,
        };
        let json = serde_json::to_value(&static_tool).unwrap();
        assert!(
            json.get("defer_loading").is_none(),
            "a static entry (None) must serialise NO defer_loading key, got {json}"
        );
    }

    #[test]
    fn mss_u1_nonstream_caller_roundtrip() {
        let callers = [
            None,
            Some(serde_json::json!({"type":"direct","opaque":["α",null]})),
            Some(
                serde_json::json!({"type":"code_execution_20250825","tool_id":"srvtoolu_origin_α"}),
            ),
            Some(
                serde_json::json!({"type":"code_execution_20260120","tool_id":"srvtoolu_origin_2026",
                "opaque":{"unchanged":true}}),
            ),
        ];
        for caller in callers {
            for kind in ["tool_use", "server_tool_use"] {
                let mut block = serde_json::json!({"type":kind,"id":"call_exact_α",
                    "name":"tool_search_tool_bm25","input":{"query":"read"}});
                if let Some(caller) = caller.clone() {
                    block["caller"] = caller;
                }
                let raw = serde_json::json!({"id":"msg_mss_u1","type":"message","role":"assistant",
                    "model":"mss-fixture","content":[block],"stop_reason":"end_turn",
                    "usage":{"input_tokens":3,"output_tokens":0}});
                let response: MessagesResponse = serde_json::from_value(raw.clone()).unwrap();
                assert_eq!(
                    serde_json::to_value(response).unwrap(),
                    raw,
                    "MSS_U1_NONSTREAM_EXACT_CALLER"
                );
            }
        }
        for caller in [
            serde_json::json!(null),
            serde_json::json!(7),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"type":"future_caller"}),
            serde_json::json!({"type":"code_execution_20250825"}),
            serde_json::json!({"type":"code_execution_20260120","tool_id":false}),
            serde_json::json!({"type":"code_execution_20260120","tool_id":""}),
        ] {
            for kind in ["tool_use", "server_tool_use"] {
                let raw = serde_json::json!({"type":kind,"id":"call_exact","name":"read",
                    "input":{},"caller":caller});
                assert!(
                    serde_json::from_value::<ContentBlock>(raw).is_err(),
                    "MSS_U1_MALFORMED_CALLER_REJECTED"
                );
            }
        }
    }

    #[test]
    fn mss_u2_nonstream_citations_presence() {
        use serde_json::json;
        let citations = vec![
            json!({"type":"char_location","cited_text":"α","document_index":0,"document_title":null,
                "start_char_index":0,"end_char_index":1,"file_id":"file_opaque_α","extra":[null,1]}),
            json!({"type":"page_location","cited_text":"page","document_index":1,"document_title":"PDF",
                "start_page_number":1,"end_page_number":1,"file_id":null}),
            json!({"type":"content_block_location","cited_text":"blocks","document_index":2,"document_title":null,
                "start_block_index":1,"end_block_index":3,"file_id":"file_blocks"}),
            json!({"type":"web_search_result_location","cited_text":"web","encrypted_index":"opaque_α",
                "title":null,"url":"https://example.invalid/web","extra":{"exact":true}}),
            json!({"type":"search_result_location","cited_text":"search","search_result_index":3,
                "source":"https://example.invalid/source","title":null,"start_block_index":0,"end_block_index":1}),
        ];
        for presence in [
            None,
            Some(json!(null)),
            Some(json!([])),
            Some(json!(citations)),
        ] {
            let mut block = json!({"type":"text","text":"exact"});
            if let Some(presence) = presence {
                block["citations"] = presence;
            }
            let raw = json!({"id":"msg_u2","type":"message","role":"assistant","model":"mss-fixture",
                "content":[block],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":0}});
            let response: MessagesResponse = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(
                serde_json::to_value(response).unwrap(),
                raw,
                "MSS_U2_NONSTREAM_PRESENCE_EXACT"
            );
        }
        for citations in [
            json!(false),
            json!({}),
            json!([null]),
            json!([{"type":"future_citation"}]),
            json!([{"type":"char_location","cited_text":"bad","document_index":-1,
                "document_title":null,"start_char_index":0,"end_char_index":1,"file_id":null}]),
        ] {
            let block = json!({"type":"text","text":"bad","citations":citations});
            assert!(
                serde_json::from_value::<ContentBlock>(block).is_err(),
                "MSS_U2_MALFORMED_CITATIONS_REJECTED"
            );
        }
    }

    #[test]
    fn mss_u4_nonstream_stop_metadata_roundtrip() {
        use serde_json::json;
        let base = json!({"id":"mss-u4-dto","type":"message","role":"assistant",
            "model":"test","content":[],"usage":{"input_tokens":1,"output_tokens":2},
            "stop_reason":"stop_sequence","stop_sequence":"end-α\"",
            "stop_details":{"type":null,"category":"bounded","explanation":null,
                "resumable":false,"fallback_has_prefill_claim":true,
                "opaque":{"missing_sibling":null,"order":[2,1]}}});
        let decoded: MessagesResponse = serde_json::from_value(base.clone()).unwrap();
        let encoded = serde_json::to_value(decoded).unwrap();
        assert_eq!(encoded, base, "MSS_U4_NONSTREAM_EXACT_STOP_METADATA");
        for field in ["stop_reason", "stop_sequence", "stop_details"] {
            for state in [
                None,
                Some(json!(null)),
                Some(if field == "stop_details" {
                    json!({})
                } else {
                    json!("")
                }),
            ] {
                let mut raw = base.clone();
                raw.as_object_mut().unwrap().remove(field);
                if let Some(value) = state {
                    raw[field] = value;
                }
                let decoded: MessagesResponse = serde_json::from_value(raw.clone()).unwrap();
                assert_eq!(
                    serde_json::to_value(decoded).unwrap(),
                    raw,
                    "MSS_U4_STOP_FIELD_PRESENCE"
                );
            }
        }
        for reason in [
            "end_turn",
            "max_tokens",
            "stop_sequence",
            "tool_use",
            "pause_turn",
            "refusal",
            "model_context_window_exceeded",
            "future_stop",
            "compaction",
        ] {
            let mut raw = base.clone();
            raw["stop_reason"] = json!(reason);
            let decoded: MessagesResponse = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), raw);
        }
        for details in [
            json!(false),
            json!([]),
            json!("not-an-object"),
            json!({"type":1}),
            json!({"category":[]}),
            json!({"explanation":true}),
        ] {
            let mut raw = base.clone();
            raw["stop_details"] = details;
            assert!(serde_json::from_value::<MessagesResponse>(raw).is_err());
        }
    }
}
