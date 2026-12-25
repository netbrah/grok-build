use super::{EncodedMessagesRequest, RequestValidationError};
use crate::AnthropicBeta;
use crate::messages::{
    ContentBlock, MessageContent, MessagesRequest, ToolChoiceParam, ToolParam, ToolResultContent,
};

/// The selected route and session permissions for this send attempt.
#[derive(Clone, Copy)]
pub struct MessagesWirePolicy<'a> {
    pub model: &'a str,
    pub max_output_tokens: u32,
    pub streaming: bool,
    /// Absent unless this attempt actually sends the context beta.
    pub context_management: Option<crate::ContextManagementCapabilities>,
    pub demoted_betas: &'a [AnthropicBeta],
}

pub use crate::request_builder::thinking_active;

#[derive(Clone)]
pub(super) struct WireFacts {
    model: Box<str>,
    max_tokens: u32,
    streaming: bool,
    active_thinking: bool,
    has_temperature: bool,
    forced_tool_choice: bool,
    shape: Result<(), &'static str>,
    deferred_tools: bool,
    effort: bool,
    context_edits: Option<Box<[crate::messages::ContextEdit]>>,
}

impl From<&MessagesRequest> for WireFacts {
    fn from(request: &MessagesRequest) -> Self {
        let forced_tool_choice = match request.tool_choice() {
            Some(ToolChoiceParam::Any { .. } | ToolChoiceParam::Tool { .. }) => true,
            Some(ToolChoiceParam::Auto { .. } | ToolChoiceParam::None) | None => false,
        };
        let deferred_tools = request.tools().is_some_and(|tools| {
            tools.iter().any(|tool| {
                matches!(tool, ToolParam::Custom(tool) if tool.defer_loading == Some(true))
            })
        }) || request.messages().iter().any(|message| {
            matches!(&message.content, MessageContent::Blocks(blocks) if has_tool_reference(blocks))
        });
        Self {
            model: request.model().into(),
            max_tokens: request.max_tokens(),
            streaming: request.stream() == Some(true),
            active_thinking: thinking_active(request.thinking()),
            has_temperature: request.temperature().is_some(),
            forced_tool_choice,
            shape: validate_shape(request),
            deferred_tools,
            context_edits: request
                .context_management()
                .map(|context| context.edits.clone().into_boxed_slice()),
            effort: request
                .output_config()
                .is_some_and(|config| !config.effort.is_absent()),
        }
    }
}

fn validate_shape(request: &MessagesRequest) -> Result<(), &'static str> {
    use crate::messages::{MessageRole, ThinkingConfig};

    if matches!(
        request.thinking(),
        Some(ThinkingConfig::Enabled { budget_tokens: 0 })
    ) {
        return Err("thinking.budget_tokens");
    }
    let mut calls = std::collections::HashSet::new();
    let mut hosted = std::collections::HashSet::new();
    for message in request.messages() {
        let MessageContent::Blocks(blocks) = &message.content else {
            continue;
        };
        for block in blocks {
            match block {
                ContentBlock::ToolUse { id, .. } | ContentBlock::ServerToolUse { id, .. } => {
                    if !matches!(message.role, MessageRole::Assistant)
                        || id.is_empty()
                        || !calls.insert(id.as_str())
                    {
                        return Err("tool_use.id");
                    }
                    if matches!(block, ContentBlock::ServerToolUse { .. }) {
                        hosted.insert(id.as_str());
                    }
                }
                ContentBlock::ToolSearchToolResult { tool_use_id, .. } => {
                    if !matches!(message.role, MessageRole::Assistant)
                        || !hosted.remove(tool_use_id.as_str())
                    {
                        return Err("tool_search_tool_result.tool_use_id");
                    }
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    content,
                    ..
                } => {
                    if !matches!(message.role, MessageRole::User)
                        || tool_use_id.is_empty()
                        || hosted.contains(tool_use_id.as_str())
                    {
                        return Err("tool_result.tool_use_id");
                    }
                    if *is_error
                        && matches!(content, ToolResultContent::Blocks(parts)
                        if parts.iter().any(|part| matches!(part, ContentBlock::Image { .. })))
                    {
                        return Err("tool_result.is_error");
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(field) = crate::conversation::outbound_lint::messages_tool_violation(request) {
        return Err(field);
    }
    // A pending call stays in local history until it has a result. Even a
    // cached carrier must contain both halves before it can be sent.
    if !hosted.is_empty() {
        return Err("server_tool_use.id");
    }
    Ok(())
}

fn has_tool_reference(blocks: &[ContentBlock]) -> bool {
    blocks.iter().any(|block| match block {
        ContentBlock::ToolReference { .. } => true,
        ContentBlock::ToolResult {
            content: ToolResultContent::Blocks(nested),
            ..
        } => has_tool_reference(nested),
        _ => false,
    })
}

/// Check the encoded body against the current route, including on cache hits.
pub fn validate_wire_request(
    encoded: &EncodedMessagesRequest,
    policy: MessagesWirePolicy<'_>,
) -> Result<(), RequestValidationError> {
    use RequestValidationError::*;

    let facts = &encoded.facts;
    if facts.model.as_ref() != policy.model {
        return Err(WirePolicyMismatch { field: "model" });
    }
    if !(1..=policy.max_output_tokens).contains(&facts.max_tokens) {
        return Err(MaxTokensOutOfRange {
            max_tokens: facts.max_tokens,
            max_output_tokens: policy.max_output_tokens,
        });
    }
    if facts.active_thinking {
        if facts.has_temperature {
            return Err(MutuallyExclusiveFields {
                a: "thinking",
                b: "temperature",
            });
        }
        if facts.forced_tool_choice {
            return Err(MutuallyExclusiveFields {
                a: "thinking",
                b: "tool_choice",
            });
        }
    }
    if policy.streaming && !facts.streaming {
        return Err(WirePolicyMismatch { field: "stream" });
    }
    for &beta in policy.demoted_betas {
        if (beta == AnthropicBeta::MidConversationToolChanges && facts.deferred_tools)
            || (beta == AnthropicBeta::Effort && facts.effort)
            || (beta == AnthropicBeta::ContextManagement && facts.context_edits.is_some())
        {
            return Err(DemotedBetaRequired { beta });
        }
    }
    if let Some(edits) = facts.context_edits.as_deref() {
        use crate::messages::ContextEdit::{ClearThinking, ClearToolUses};
        let permitted = policy.context_management.unwrap_or_default();
        let valid = matches!(edits, [ClearThinking] | [ClearToolUses] | [ClearThinking, ClearToolUses])
            && (!edits.contains(&ClearThinking)
                || (facts.active_thinking && permitted.clear_thinking_20251015))
            && (!edits.contains(&ClearToolUses) || permitted.clear_tool_uses_20250919);
        if !valid {
            return Err(WirePolicyMismatch { field: "context_management" });
        }
    }
    if let Err(field) = facts.shape {
        return Err(WirePolicyMismatch { field });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{Message, MessageRole, MessagesRequestParts, ThinkingConfig};
    use crate::request_builder::DraftMessagesRequest;
    use crate::request_validation::validate_and_encode_messages_request;
    use serde_json::json;

    const POLICY: MessagesWirePolicy<'static> = MessagesWirePolicy {
        model: "sample-model",
        max_output_tokens: 8,
        streaming: false,
        demoted_betas: &[],
        context_management: None,
    };

    fn request() -> MessagesRequestParts {
        MessagesRequestParts {
            model: "sample-model".into(),
            messages: vec![Message {
                role: MessageRole::User,
                content: MessageContent::Text("hi".into()),
            }],
            max_tokens: 8,
            ..Default::default()
        }
    }

    fn encode(parts: MessagesRequestParts) -> EncodedMessagesRequest {
        validate_and_encode_messages_request(&MessagesRequest::from_parts(parts)).unwrap()
    }

    #[test]
    fn both_encoders_preserve_standalone_budgets_and_enforce_the_current_cap_at_send() {
        for (max_tokens, cap, valid) in [
            (0, 8, false),
            (1, 8, true),
            (8, 8, true),
            (8, 7, false),
            (1, 0, false),
        ] {
            let request = MessagesRequest::from_parts(MessagesRequestParts {
                max_tokens,
                ..request()
            });
            let direct = validate_and_encode_messages_request(&request).unwrap();
            let draft = DraftMessagesRequest::new(request)
                .validate()
                .unwrap()
                .encode()
                .unwrap();
            assert_eq!(direct.as_bytes(), draft.as_bytes());
            let policy = MessagesWirePolicy {
                max_output_tokens: cap,
                ..POLICY
            };
            for encoded in [direct, draft] {
                let expected = if valid {
                    Ok(())
                } else {
                    Err(RequestValidationError::MaxTokensOutOfRange {
                        max_tokens,
                        max_output_tokens: cap,
                    })
                };
                assert_eq!(validate_wire_request(&encoded, policy), expected);
            }
        }
    }

    #[test]
    fn cached_body_must_match_the_model_and_streaming_send() {
        let mut parts = request();
        let cached = encode(parts.clone());
        assert_eq!(validate_wire_request(&cached, POLICY), Ok(()));
        let other = MessagesWirePolicy {
            model: "another-model",
            ..POLICY
        };
        assert_eq!(
            validate_wire_request(&cached, other),
            Err(RequestValidationError::WirePolicyMismatch { field: "model" })
        );
        let streaming = MessagesWirePolicy {
            streaming: true,
            ..POLICY
        };
        assert_eq!(
            validate_wire_request(&cached, streaming),
            Err(RequestValidationError::WirePolicyMismatch { field: "stream" })
        );
        parts.stream = Some(true);
        let encoded = encode(parts);
        assert_eq!(validate_wire_request(&encoded, streaming), Ok(()));
        assert_eq!(validate_wire_request(&encoded, POLICY), Ok(()));
        assert_eq!(
            format!("{cached:?}"),
            format!("EncodedMessagesRequest {{ bytes: {} }}", cached.len())
        );
    }

    #[test]
    fn only_active_thinking_forbids_temperature_and_forced_choices() {
        for (thinking, active) in [
            (None, false),
            (Some(ThinkingConfig::Disabled), false),
            (Some(ThinkingConfig::Enabled { budget_tokens: 1 }), true),
            (Some(ThinkingConfig::Adaptive { display: None }), true),
        ] {
            let mut parts = MessagesRequestParts {
                thinking,
                ..request()
            };
            let conflict =
                |b| Err(RequestValidationError::MutuallyExclusiveFields { a: "thinking", b });
            assert_eq!(
                validate_wire_request(&encode(parts.clone()), POLICY),
                Ok(())
            );
            for (choice, forced) in [
                (
                    ToolChoiceParam::Auto {
                        disable_parallel_tool_use: Some(true),
                    },
                    false,
                ),
                (ToolChoiceParam::None, false),
                (
                    ToolChoiceParam::Any {
                        disable_parallel_tool_use: None,
                    },
                    true,
                ),
                (
                    ToolChoiceParam::Tool {
                        name: "lookup".into(),
                        disable_parallel_tool_use: None,
                    },
                    true,
                ),
            ] {
                parts.tool_choice = Some(choice);
                let expected = if active && forced {
                    conflict("tool_choice")
                } else {
                    Ok(())
                };
                assert_eq!(
                    validate_wire_request(&encode(parts.clone()), POLICY),
                    expected
                );
            }
            parts.tool_choice = None;
            parts.temperature = Some(1.0);
            let expected = if active {
                conflict("temperature")
            } else {
                Ok(())
            };
            assert_eq!(validate_wire_request(&encode(parts), POLICY), expected);
        }
    }

    #[test]
    fn cached_proofs_reject_zero_thinking_and_invalid_tool_shapes() {
        let mut zero = request();
        zero.thinking = Some(ThinkingConfig::Enabled { budget_tokens: 0 });
        let mut pending = request();
        pending.messages = serde_json::from_value(json!([
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[{"type":"server_tool_use","id":"call","name":"tool_search_tool_regex","input":{}}]}
        ])).unwrap();
        let mut deferred = request();
        deferred.tools = Some(
            serde_json::from_value(json!([
                {"name":"lookup","input_schema":{"type":"object"},"defer_loading":true}
            ]))
            .unwrap(),
        );
        let mut reference = request();
        reference.messages = serde_json::from_value(json!([
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[{"type":"tool_use","id":"call","name":"search","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call",
                "content":[{"type":"tool_reference","tool_name":"missing"}]}]}
        ])).unwrap();
        let mut error_media = reference.clone();
        *error_media.messages.last_mut().unwrap() = serde_json::from_value(json!({
            "role":"user","content":[{"type":"tool_result","tool_use_id":"call","is_error":true,
                "content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}]}]
        })).unwrap();
        for (parts, field) in [
            (zero, "thinking.budget_tokens"),
            (pending, "server_tool_use.id"),
            (deferred, "H-12"),
            (reference, "H-11"),
            (error_media, "tool_result.is_error"),
        ] {
            let proof = encode(parts);
            assert_eq!(
                validate_wire_request(&proof, POLICY),
                Err(RequestValidationError::WirePolicyMismatch { field })
            );
        }
    }

    #[test]
    fn demoting_a_beta_invalidates_only_cached_bodies_that_depend_on_it() {
        let mut deferred = request();
        deferred.tools = Some(
            serde_json::from_value(json!([
                {"name":"search","input_schema":{"type":"object"}},
                {"name":"lookup","input_schema":{"type":"object"},"defer_loading":true}
            ]))
            .unwrap(),
        );
        let mut references = request();
        references.tools = Some(
            serde_json::from_value(json!([
                {"name":"lookup","input_schema":{"type":"object"}}
            ]))
            .unwrap(),
        );
        references.messages = serde_json::from_value(json!([
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[{"type":"tool_use","id":"call","name":"search","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call",
                "content":[{"type":"tool_reference","tool_name":"lookup"}]}]}
        ])).unwrap();
        let mut effort = request();
        effort.output_config = Some(serde_json::from_value(json!({"effort":"high"})).unwrap());
        for (parts, beta) in [
            (deferred, AnthropicBeta::MidConversationToolChanges),
            (references, AnthropicBeta::MidConversationToolChanges),
            (effort, AnthropicBeta::Effort),
        ] {
            let cached = encode(parts);
            assert_eq!(validate_wire_request(&cached, POLICY), Ok(()));
            let unrelated = MessagesWirePolicy {
                demoted_betas: &[AnthropicBeta::ClaudeCode],
                ..POLICY
            };
            assert_eq!(validate_wire_request(&cached, unrelated), Ok(()));
            let demoted = MessagesWirePolicy {
                demoted_betas: &[beta],
                ..POLICY
            };
            assert_eq!(
                validate_wire_request(&cached, demoted),
                Err(RequestValidationError::DemotedBetaRequired { beta })
            );
            assert_eq!(validate_wire_request(&encode(request()), demoted), Ok(()));
        }
    }
}
