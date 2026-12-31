use super::test_support::*;
use super::*;

use super::messages::{
    clean_orphaned_blocks_by_adjacency, clean_orphaned_items, hoist_tool_results_to_front,
    repair_trailing_assistant, strip_thinking_blocks,
};

fn messages_test_request(reasoning_effort: Option<crate::ReasoningEffort>) -> ConversationRequest {
    ConversationRequest {
        items: vec![ConversationItem::user("Hello")],
        model: Some("test-model".to_string()),
        reasoning_effort,
        ..Default::default()
    }
}

#[test]
fn json_schema_and_reasoning_effort_are_orthogonal_in_output_config() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": { "x": { "type": "string" } },
        "required": ["x"]
    });
    let mut req = ConversationRequest::from_items(vec![ConversationItem::user("go")])
        .with_json_schema(schema);
    req.reasoning_effort = Some(crate::ReasoningEffort::High);

    let msgs = build_messages_request(&req);
    let oc = msgs.output_config().expect("output_config present");
    assert_eq!(oc.effort.as_ref(), Some(&"high".to_owned()));
    assert!(oc.format.as_ref().is_some());
    assert!(
        msgs.thinking().is_some(),
        "thinking set when effort is present"
    );
}

#[test]
fn test_messages_request_wire_format_for_supported_variants() {
    for (variant, expected) in [
        (crate::ReasoningEffort::Low, "low"),
        (crate::ReasoningEffort::Medium, "medium"),
        (crate::ReasoningEffort::High, "high"),
        (crate::ReasoningEffort::Xhigh, "xhigh"),
        (crate::ReasoningEffort::Max, "max"),
    ] {
        let req = messages_test_request(Some(variant));
        let msgs = build_messages_request(&req);
        let json = serde_json::to_value(&msgs).unwrap();
        assert_eq!(
            json.pointer("/output_config/effort")
                .and_then(|v| v.as_str()),
            Some(expected),
            "{variant:?} should map to output_config.effort={expected:?}; got: {json:#}",
        );
        assert_eq!(
            json.pointer("/thinking/type").and_then(|v| v.as_str()),
            Some("adaptive"),
            "{variant:?} should auto-pair thinking.type=adaptive; got: {json:#}",
        );
    }
}

#[test]
fn test_messages_request_omits_output_config_when_no_supported_effort() {
    let none_or_unsupported = [
        None,
        Some(crate::ReasoningEffort::None),
        Some(crate::ReasoningEffort::Minimal),
    ];
    for input in none_or_unsupported {
        let req = messages_test_request(input);
        let msgs = build_messages_request(&req);
        assert!(
            msgs.output_config().is_none(),
            "input {input:?} must not produce output_config",
        );
        assert!(
            msgs.thinking().is_none(),
            "input {input:?} must not auto-pair thinking",
        );
    }
}

#[test]
fn test_messages_request_thinking_carries_summarized_display() {
    let req = ConversationRequest {
        reasoning_effort: Some(crate::ReasoningEffort::High),
        ..ConversationRequest::from_items(vec![ConversationItem::user("hi")])
            .with_model("messages-compatible-model")
    };
    let msg = build_messages_request(&req);
    let json = serde_json::to_value(&msg).unwrap();
    assert_eq!(
        json.pointer("/thinking/type").and_then(|v| v.as_str()),
        Some("adaptive"),
        "thinking.type should be 'adaptive'; got: {json:#}",
    );
    assert_eq!(
        json.pointer("/thinking/display").and_then(|v| v.as_str()),
        Some("summarized"),
        "thinking.display must be 'summarized' so 4.7+ surfaces thinking content; got: {json:#}",
    );
}

#[test]
fn test_messages_request_omits_thinking_when_effort_unset() {
    let req = ConversationRequest::from_items(vec![ConversationItem::user("hi")])
        .with_model("messages-compatible-model");
    let msg = build_messages_request(&req);
    let json = serde_json::to_value(&msg).unwrap();
    assert!(
        json.get("thinking").is_none()
            || json
                .pointer("/thinking")
                .map(|v| v.is_null())
                .unwrap_or(false),
        "thinking must be absent when reasoning_effort is unset; got: {json:#}",
    );
    assert!(
        json.get("output_config").is_none()
            || json
                .pointer("/output_config")
                .map(|v| v.is_null())
                .unwrap_or(false),
        "output_config must be absent when reasoning_effort is unset; got: {json:#}",
    );
}

#[test]
fn test_messages_request_previous_tip_skips_a_trailing_user_run() {
    let mut items = vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::user("Fix the bug"),
    ];
    items.extend(agent_turn(0));
    items.extend(agent_turn(1));
    // The shape after a parallel batch: tool results, then followups.
    items.push(ConversationItem::user("[Image content]"));
    items.push(ConversationItem::user("<system-reminder>"));

    let json = serde_json::to_value(build_messages_request(
        &ConversationRequest::from_items(items).with_model("messages-compatible-model"),
    ))
    .unwrap();
    let Some(messages) = json.get("messages").and_then(|v| v.as_array()) else {
        panic!("expected messages array: {json:#}");
    };

    let marked: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| marker_on_last_block(m).is_some())
        .map(|(i, _)| i)
        .collect();
    let last_assistant = messages
        .iter()
        .rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        .unwrap();
    let [prev_tip, tip] = marked.as_slice() else {
        panic!("tip and previous tip only: {json:#}");
    };
    assert_eq!(*tip, messages.len() - 1, "tip: {json:#}");
    assert!(
        *prev_tip < last_assistant,
        "the previous tip must sit before the last assistant turn, not inside \
             the trailing user run; got {marked:?} in {json:#}",
    );
}

#[test]
fn test_messages_request_cache_breakpoint_marks_an_image_tip() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::User(UserItem {
            content: vec![
                ContentPart::Text {
                    text: "what is in this screenshot".into(),
                },
                ContentPart::Image {
                    url: "data:image/png;base64,iVBOR".into(),
                },
            ],
            ..Default::default()
        }),
    ])
    .with_model("messages-compatible-model");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let Some(first_msg) = json
        .get("messages")
        .and_then(|v| v.as_array())
        .and_then(|m| m.first())
    else {
        panic!("expected first message: {json:#}");
    };
    let Some(blocks) = first_msg.get("content").and_then(|c| c.as_array()) else {
        panic!("expected content array: {json:#}");
    };

    assert_eq!(
        blocks
            .last()
            .and_then(|b| b.get("type"))
            .and_then(|t| t.as_str()),
        Some("image")
    );
    assert_eq!(
        marker_on_last_block(first_msg),
        Some("ephemeral"),
        "{json:#}",
    );
    assert!(
        blocks
            .first()
            .is_some_and(|b| b.get("cache_control").is_none()),
        "{json:#}"
    );
}

#[test]
fn test_messages_request_cache_breakpoint_skips_thinking() {
    // The reasoning item carries a signature: an unsigned thinking block would
    // be stripped from the latest assistant by the MW-1 three-part replay rule
    // before the cache window runs, and the skip would have nothing to act on.
    let mut reasoning = synthesized_reasoning_item("weighing options");
    reasoning.encrypted_content = Some("test_signature".to_string());
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("Fix the bug"),
        ConversationItem::Reasoning(reasoning.into()),
        // t4″: own-slug owner; an ownerless signed block is suppressed.
        ConversationItem::assistant_with_model("Fixed it.", "messages-compatible-model"),
    ])
    .with_model("messages-compatible-model");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let Some(asst) = json
        .get("messages")
        .and_then(|v| v.as_array())
        .and_then(|m| m.get(1))
    else {
        panic!("expected assistant message: {json:#}");
    };
    let Some(blocks) = asst.get("content").and_then(|c| c.as_array()) else {
        panic!("expected content array: {json:#}");
    };

    let thinking = blocks
        .iter()
        .find(|b| b.get("type").and_then(|t| t.as_str()) == Some("thinking"))
        .expect("reasoning should emit a thinking block");
    assert!(thinking.get("cache_control").is_none(), "{json:#}");
    // The trailing-assistant repair appends a synthetic user sentinel after
    // this assistant turn, so the cache-breakpoint tip lands on the sentinel
    // (the R2 interaction, pinned by
    // history_cache_control_lands_on_synthetic_user_after_trailing_assistant);
    // the thinking-bearing assistant keeps no marker at all.
    for block in blocks {
        assert!(block.get("cache_control").is_none(), "{json:#}");
    }
    assert_eq!(
        marker_on_last_block(&json["messages"][2]),
        Some("ephemeral"),
        "{json:#}",
    );
}

/// ANTHROPIC-WIRE-1 (cut 3): the configured retention tier lands on the
/// STABLE-HEAD breakpoint only — the last system block carries
/// `ttl: "1h"`, while the tip and previous-boundary breakpoints stay 5m (no
/// ttl key), so every 1h breakpoint precedes every 5m on the wire (the
/// RUBRIC ordering rule).
#[test]
fn test_messages_request_cache_ttl_lands_on_stable_head_only() {
    let mut items = vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::user("Fix the bug"),
    ];
    items.extend(agent_turn(0));
    items.push(ConversationItem::assistant("done"));
    items.push(ConversationItem::user("last"));
    let mut req = ConversationRequest::from_items(items).with_model("messages-compatible-model");
    req.cache_ttl = Some("1h".to_owned());

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();

    // Stable head: a system block carrying a breakpoint forces the blocks
    // form, and the LAST system block carries the 1h tier.
    let head = json["system"]
        .as_array()
        .expect("a system with a cache breakpoint must serialize as blocks");
    assert_eq!(
        head.last().unwrap()["cache_control"],
        serde_json::json!({ "type": "ephemeral", "ttl": "1h" }),
        "the stable head adopts the configured 1h tier; {json:#}"
    );
    // Tip + previous boundary: 5m (no ttl key).
    let messages = json["messages"].as_array().unwrap();
    let tip = messages.last().unwrap();
    assert_eq!(
        tip["content"].as_array().unwrap().last().unwrap()["cache_control"],
        serde_json::json!({ "type": "ephemeral" }),
        "the tip breakpoint stays 5m; {json:#}"
    );
    assert_eq!(
        count_cache_control(&json),
        3,
        "head (1h) + previous (5m) + tip (5m); {json:#}"
    );
}

/// ANTHROPIC-WIRE-1 (cut 3): with no system prefix the head tier lands on
/// the FIRST message — marked last so it wins the head/previous-boundary
/// collision on that same message — and the tip stays 5m.
#[test]
fn test_messages_request_cache_ttl_without_system_prefix_lands_on_first_message() {
    let items = vec![
        ConversationItem::user("Fix the bug"),
        ConversationItem::assistant("done"),
    ];
    let mut req = ConversationRequest::from_items(items).with_model("messages-compatible-model");
    req.cache_ttl = Some("1h".to_owned());

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let messages = json["messages"].as_array().unwrap();

    assert_eq!(
        messages[0]["content"].as_array().unwrap().last().unwrap()["cache_control"],
        serde_json::json!({ "type": "ephemeral", "ttl": "1h" }),
        "no system prefix: the first message is the stable head; {json:#}"
    );
    let tip = messages.last().unwrap();
    assert_eq!(
        tip["content"].as_array().unwrap().last().unwrap()["cache_control"],
        serde_json::json!({ "type": "ephemeral" }),
        "the tip breakpoint stays 5m; {json:#}"
    );
    assert_eq!(
        count_cache_control(&json),
        2,
        "head (1h, wins the collision) + tip (5m); {json:#}"
    );
}

/// ANTHROPIC-WIRE-1 (cut 3): "5m" (the wire default) and unknown tiers
/// serialize NO ttl field anywhere — only "1h" touches the wire.
#[test]
fn test_messages_request_cache_ttl_5m_and_unknown_serialize_no_ttl() {
    for ttl in ["5m", "7d"] {
        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::system("You are a helpful assistant."),
            ConversationItem::user("Fix the bug"),
            ConversationItem::assistant("done"),
        ])
        .with_model("messages-compatible-model");
        req.cache_ttl = Some(ttl.to_owned());

        let json = serde_json::to_value(build_messages_request(&req)).unwrap();
        let wire = serde_json::to_string(&json).unwrap();
        assert!(
            !wire.contains("\"ttl\""),
            "tier {ttl}: the wire default 5m serializes no ttl field; {json:#}"
        );
    }
}

/// ANTHROPIC-WIRE-1 (cut 3, default-wire parity): with no tier configured
/// the wire is byte-identical to pre-cut — no ttl key anywhere, no extra
/// breakpoint on a no-system transcript.
///
/// W2 nit (W1 review finding 2): the frozen fixtures below are the exact
/// serialized bytes of these two requests on the PRE-CUT commit (78a236f),
/// captured via a scratch worktree of that commit — the pre-cut
/// `build_messages_request` output, byte for byte. Any drift of the
/// default (no-tier) wire from pre-cut now fails this test.
const PRE_CUT_WIRE_WITH_SYSTEM: &str = r#"{"model":"messages-compatible-model","messages":[{"role":"user","content":[{"type":"text","text":"Fix the bug","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"done"}]},{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"You are a helpful assistant.","cache_control":{"type":"ephemeral"}}]}"#;
const PRE_CUT_WIRE_NO_SYSTEM: &str = r#"{"model":"messages-compatible-model","messages":[{"role":"user","content":[{"type":"text","text":"Fix the bug","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"done"}]},{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0}"#;
#[test]
fn test_messages_request_cache_ttl_unset_keeps_wire_byte_identical() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::user("Fix the bug"),
        ConversationItem::assistant("done"),
    ])
    .with_model("messages-compatible-model");
    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    assert_eq!(
        serde_json::to_string(&json).unwrap(),
        PRE_CUT_WIRE_WITH_SYSTEM,
        "with-system no-tier wire must stay byte-identical to the frozen \
         pre-cut fixture; {json:#}"
    );
    assert!(
        !serde_json::to_string(&json).unwrap().contains("ttl"),
        "unset tier: no ttl field on the wire; {json:#}"
    );

    let no_system = ConversationRequest::from_items(vec![
        ConversationItem::user("Fix the bug"),
        ConversationItem::assistant("done"),
    ])
    .with_model("messages-compatible-model");
    let json = serde_json::to_value(build_messages_request(&no_system)).unwrap();
    assert_eq!(
        serde_json::to_string(&json).unwrap(),
        PRE_CUT_WIRE_NO_SYSTEM,
        "no-system no-tier wire must stay byte-identical to the frozen \
         pre-cut fixture; {json:#}"
    );
    let messages = json["messages"].as_array().unwrap();
    assert_eq!(
        messages[0]["content"].as_array().unwrap().last().unwrap()["cache_control"],
        serde_json::json!({ "type": "ephemeral" }),
        "no-system no-tier: the previous-boundary breakpoint keeps its \
         pre-cut 5m shape and no head breakpoint is added; {json:#}"
    );
    assert_eq!(
        count_cache_control(&json),
        2,
        "no-system no-tier: previous + tip only (the pre-cut shape); {json:#}"
    );
}

/// ANTHROPIC-WIRE-1 (cut 5): the standalone-builder full matrix over ALL 17
/// pinned claude slugs, no budget. The 10 adopted spellings (6 raw + 4
/// dotted via alias) serialize their explicit 128_000 caps, the 3 haiku
/// rows 64_000, and the 4 slugs with no row in either spelling (the
/// opus/sonnet 4.5 pairs) serialize the pre-warm 0 (rule 4 — the pipeline
/// client fill is what floors those at 64K; see the sampler matrix test).
#[test]
fn test_messages_request_r5_full_matrix_no_budget() {
    let cases: &[(&str, u64)] = &[
        // 128000 — raw agreement rows:
        ("claude-sonnet-5", 128_000),
        ("claude-opus-5", 128_000),
        ("claude-opus-4-8", 128_000),
        ("claude-opus-4-7", 128_000),
        ("claude-opus-4-6", 128_000),
        ("claude-sonnet-4-6", 128_000),
        // 128000 — dotted spellings resolved via the cut-5 alias:
        ("claude-opus-4.6", 128_000),
        ("claude-opus-4.7", 128_000),
        ("claude-opus-4.8", 128_000),
        ("claude-sonnet-4.6", 128_000),
        // 64000 — haiku agreement rows:
        ("claude-haiku-4.5", 64_000),
        ("claude-haiku-4-5", 64_000),
        ("claude-haiku-4-5-20251001", 64_000),
        // No row in either spelling: pre-warm 0 (builder rule 4).
        ("claude-opus-4.5", 0),
        ("claude-opus-4-5", 0),
        ("claude-sonnet-4.5", 0),
        ("claude-sonnet-4-5", 0),
    ];
    for &(slug, expected) in cases {
        let req =
            ConversationRequest::from_items(vec![ConversationItem::user("hi")]).with_model(slug);
        let json = serde_json::to_value(build_messages_request(&req)).unwrap();
        assert_eq!(
            json["max_tokens"].as_u64(),
            Some(expected),
            "slug {slug}: no-budget max_tokens must be {expected}"
        );
    }
}

#[test]
fn test_btw_cross_api_messages_no_regressions() {
    let items = btw_prepare_items(btw_mid_turn_conversation());
    let req = ConversationRequest::from_items(items);
    let msg = build_messages_request(&req);
    let json = serde_json::to_value(&msg).unwrap();

    let messages = json.get("messages").unwrap().as_array().unwrap();

    // No thinking blocks anywhere.
    for (i, m) in messages.iter().enumerate() {
        if let Some(content) = m.get("content").and_then(|c| c.as_array()) {
            for block in content {
                assert_ne!(
                    block.get("type").and_then(|t| t.as_str()),
                    Some("thinking"),
                    "messages[{i}] must not contain thinking blocks",
                );
            }
        }
    }

    // Last assistant message must not have unanswered tool_use.
    let last_assistant = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        .expect("should have an assistant message");
    if let Some(content) = last_assistant.get("content").and_then(|c| c.as_array()) {
        for block in content {
            assert_ne!(
                block.get("type").and_then(|t| t.as_str()),
                Some("tool_use"),
                "last assistant in btw request must not have unanswered tool_use",
            );
        }
    }

    // Top-level thinking must be absent (no reasoning_effort set).
    assert!(
        json.get("thinking").is_none() || json.pointer("/thinking").is_some_and(|v| v.is_null()),
        "top-level thinking must be absent; got: {json:#}",
    );

    assert!(
        json.get("temperature").is_none()
            || json.pointer("/temperature").is_some_and(|v| v.is_null()),
        "temperature must be absent so proxy defaults can apply; got: {json:#}",
    );

    // The completed tool pair (call_1) must survive.
    let has_tool_use_call_1 = messages.iter().any(|m| {
        m.get("content")
            .and_then(|c| c.as_array())
            .is_some_and(|blocks| {
                blocks.iter().any(|b| {
                    b.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                        && b.get("id").and_then(|id| id.as_str()) == Some("call_1")
                })
            })
    });
    assert!(
        has_tool_use_call_1,
        "completed tool_use call_1 must survive"
    );

    let has_tool_result_call_1 = messages.iter().any(|m| {
        m.get("content")
            .and_then(|c| c.as_array())
            .is_some_and(|blocks| {
                blocks.iter().any(|b| {
                    b.get("type").and_then(|t| t.as_str()) == Some("tool_result")
                        && b.get("tool_use_id").and_then(|id| id.as_str()) == Some("call_1")
                })
            })
    });
    assert!(
        has_tool_result_call_1,
        "completed tool_result for call_1 must survive"
    );
}

#[test]
fn test_tool_result_with_images_to_anthropic() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("Read this"),
        ConversationItem::Assistant(AssistantItem {
            content: String::new().into(),
            tool_calls: vec![ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            }],
            model_id: None,
            model_fingerprint: None,
            reasoning_effort: None,
        }),
        ConversationItem::tool_result_with_images(
            "call_1",
            "Read image file: photo.png",
            vec![ContentPart::Image {
                url: "data:image/png;base64,iVBOR".into(),
            }],
        ),
    ]);

    let messages_req = build_messages_request(&req);

    // Find the user message that contains the tool result (the Messages API wraps tool results in user messages)
    let tool_result_msg = messages_req
        .messages()
        .iter()
        .find(|m| {
            if let crate::messages::MessageContent::Blocks(blocks) = &m.content {
                blocks
                    .iter()
                    .any(|b| matches!(b, crate::messages::ContentBlock::ToolResult { .. }))
            } else {
                false
            }
        })
        .expect("Expected a message with ToolResult block");

    let crate::messages::MessageContent::Blocks(blocks) = &tool_result_msg.content else {
        panic!("Expected Blocks");
    };
    let tool_result_block = blocks
        .iter()
        .find_map(|b| {
            if let crate::messages::ContentBlock::ToolResult { content, .. } = b {
                Some(content)
            } else {
                None
            }
        })
        .unwrap();

    let crate::messages::ToolResultContent::Blocks(inner) = tool_result_block else {
        panic!("Expected ToolResultContent::Blocks, got Text");
    };
    let [t0, t1] = inner.as_slice() else {
        panic!("expected two inner blocks: {inner:?}");
    };
    assert!(
        matches!(t0, crate::messages::ContentBlock::Text { text, .. } if text == "Read image file: photo.png")
    );
    assert!(
        matches!(t1, crate::messages::ContentBlock::Image { source: crate::messages::ImageSource::Base64 { media_type, data }, .. } if media_type == "image/png" && data == "iVBOR")
    );
}

#[test]
fn upgrade_legacy_reasoning_singular_anthropic_no_id() {
    // Messages streaming sets id = "" (see stream/messages.rs:340).
    // The upgrader must still emit a sibling carrying text and signature
    let raw = serde_json::json!({
        "type": "assistant",
        "content": "answer",
        "reasoning": {
            "text": "Let me think about this...",
            "encrypted": "signature-bytes-here",
            "id": ""
        },
        "model_id": "messages-compatible-model"
    });
    let mut seen = std::collections::HashSet::new();
    let siblings = upgrade_legacy_reasoning(&raw, &mut seen);
    assert_eq!(siblings.len(), 1);
    let Some(ConversationItem::Reasoning(r)) = siblings.first() else {
        panic!("expected Reasoning sibling: {siblings:?}");
    };
    assert_eq!(r.id.as_deref(), Some(""));
    assert_eq!(r.encrypted_content.as_deref(), Some("signature-bytes-here"));
}

// ============================================================================
// D6 golden — fixture F (spec MW-1 D6)
//
// F = user -> assistant+tool_call -> tool_result -> user; model=claude-sonnet-5,
// reasoning_effort=None, max_output_tokens SET, no Reasoning items, no orphaned
// pairs, not ending on assistant. The checked-in golden is the pre-MW-1
// serialization; it must hold after every MW-1 stage lands.
// ============================================================================

fn fixture_f() -> ConversationRequest {
    ConversationRequest {
        items: vec![
            ConversationItem::user("user turn one"),
            ConversationItem::Assistant(AssistantItem {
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

/// The S-021 adjacency invariant (A1 property): every tool_use block's id has a
/// matching tool_result in the immediately following user message, and vice
/// versa.
fn check_adjacency_invariant(messages: &[crate::messages::Message]) -> Result<(), String> {
    use crate::messages::{ContentBlock, MessageContent, MessageRole};

    fn block_ids<'a>(
        msg: &'a crate::messages::Message,
        pick: impl Fn(&'a ContentBlock) -> Option<&'a str>,
    ) -> Vec<&'a str> {
        match &msg.content {
            MessageContent::Blocks(blocks) => blocks.iter().filter_map(pick).collect(),
            MessageContent::Text(_) => Vec::new(),
        }
    }
    for (i, msg) in messages.iter().enumerate() {
        if matches!(msg.role, MessageRole::Assistant) {
            let use_ids = block_ids(msg, |b| match b {
                ContentBlock::ToolUse { id, .. } => Some(id),
                _ => None,
            });
            if use_ids.is_empty() {
                continue;
            }
            let Some(next) = messages.get(i + 1) else {
                return Err(format!(
                    "messages[{i}]: tool_use must be followed by a message"
                ));
            };
            if !matches!(next.role, MessageRole::User) {
                return Err(format!(
                    "messages[{i}]: tool_use must be followed by a user message, got {next:?}"
                ));
            }
            let result_ids = block_ids(next, |b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id),
                _ => None,
            });
            for id in use_ids {
                if !result_ids.contains(&id) {
                    return Err(format!(
                        "messages[{i}]: tool_use {id} has no matching tool_result in messages[{}]",
                        i + 1
                    ));
                }
            }
        }
        if matches!(msg.role, MessageRole::User) {
            let result_ids = block_ids(msg, |b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id),
                _ => None,
            });
            for id in result_ids {
                let Some(prev) = messages.get(i - 1) else {
                    return Err(format!(
                        "messages[{i}]: tool_result {id} must be preceded by a message"
                    ));
                };
                if !matches!(prev.role, MessageRole::Assistant) {
                    return Err(format!(
                        "messages[{i}]: tool_result {id} must follow an assistant message, got {prev:?}"
                    ));
                }
                let use_ids = block_ids(prev, |b| match b {
                    ContentBlock::ToolUse { id, .. } => Some(id),
                    _ => None,
                });
                if !use_ids.contains(&id) {
                    return Err(format!(
                        "messages[{i}]: tool_result {id} has no matching tool_use in messages[{}]",
                        i - 1
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Asserting wrapper for the A1 adjacency invariant.
fn assert_adjacency_invariant(messages: &[crate::messages::Message]) {
    check_adjacency_invariant(messages).expect("adjacency invariant violated");
}

#[test]
fn d6_golden_f_serialization_holds() {
    let json = serde_json::to_string(&build_messages_request(&fixture_f())).unwrap();
    let golden = include_str!("../../testdata/messages_golden_f.json");
    assert_eq!(
        json, golden,
        "MW-2 D6 golden F drifted. Re-baselining is allowed only when a
         pipeline stage changes (spec D6); every such change must be
         disclosed in the commit body."
    );
}

#[test]
fn d6_golden_f_invariants() {
    let req = fixture_f();
    // F's invariants (spec D6)
    assert_eq!(req.model.as_deref(), Some("claude-sonnet-5"));
    assert!(req.reasoning_effort.is_none(), "F has no reasoning effort");
    assert_eq!(
        req.max_output_tokens,
        Some(4096),
        "F has max_output_tokens SET"
    );
    assert!(
        !req.items
            .iter()
            .any(|i| matches!(i, ConversationItem::Reasoning(_))),
        "F has no Reasoning items"
    );
    let msgs = build_messages_request(&req);
    assert_eq!(
        msgs.max_tokens(),
        4096,
        "max_tokens carries the request value"
    );
    assert!(
        !msgs.messages().is_empty()
            && matches!(
                msgs.messages().last().unwrap().role,
                crate::messages::MessageRole::User
            ),
        "F does not end on assistant (no repair expected)"
    );
    assert_adjacency_invariant(msgs.messages());
    for (i, msg) in msgs.messages().iter().enumerate() {
        if let crate::messages::MessageContent::Blocks(blocks) = &msg.content {
            for block in blocks {
                assert!(
                    !matches!(
                        block,
                        crate::messages::ContentBlock::Thinking { .. }
                            | crate::messages::ContentBlock::RedactedThinking { .. }
                    ),
                    "messages[{i}]: F must carry no thinking blocks"
                );
            }
        }
    }
}

// ============================================================================
// MW-1 stage helpers (typed message constructors for unit tests)
// ============================================================================

fn m_user(blocks: Vec<crate::messages::ContentBlock>) -> crate::messages::Message {
    crate::messages::Message {
        role: crate::messages::MessageRole::User,
        content: crate::messages::MessageContent::Blocks(blocks),
    }
}

fn m_assistant(blocks: Vec<crate::messages::ContentBlock>) -> crate::messages::Message {
    crate::messages::Message {
        role: crate::messages::MessageRole::Assistant,
        content: crate::messages::MessageContent::Blocks(blocks),
    }
}

fn m_text(text: &str) -> crate::messages::ContentBlock {
    crate::messages::ContentBlock::Text {
        text: text.to_string(),
        citations: crate::presence::WirePresence::missing(),
        cache_control: None,
    }
}

fn m_tool_use(id: &str) -> crate::messages::ContentBlock {
    crate::messages::ContentBlock::ToolUse {
        id: id.to_string(),
        name: "shell".to_string(),
        input: serde_json::json!({}),
        caller: None,
        cache_control: None,
    }
}

fn m_tool_result(id: &str) -> crate::messages::ContentBlock {
    crate::messages::ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content: crate::messages::ToolResultContent::Text("out".to_string()),
        is_error: false,
        cache_control: None,
    }
}

fn mk_call(id: &str) -> ToolCall {
    ToolCall {
        namespace: None,
        id: id.into(),
        name: "shell".to_string(),
        arguments: r#"{"cmd":"ls"}"#.into(),
    }
}

fn blocks_of(msg: &crate::messages::Message) -> &[crate::messages::ContentBlock] {
    match &msg.content {
        crate::messages::MessageContent::Blocks(blocks) => blocks,
        _ => panic!("expected block content: {msg:?}"),
    }
}

fn sentinel_text(msg: &crate::messages::Message) -> &str {
    let blocks = blocks_of(msg);
    assert_eq!(
        blocks.len(),
        1,
        "the sentinel is a single text block: {blocks:?}"
    );
    let crate::messages::ContentBlock::Text { text, .. } = &blocks[0] else {
        panic!("sentinel must be a text block: {blocks:?}");
    };
    text
}

// ============================================================================
// (a) Orphan cleanup — S-005 (item level) + S-021 (message level)
// ============================================================================

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: orphan_cleanup_empty_input (adapted)
#[test]
fn orphan_cleanup_empty_input() {
    assert!(
        clean_orphaned_items(&[]).is_empty(),
        "empty input should produce empty output"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: orphan_cleanup_paired_preserved (adapted)
#[test]
fn orphan_cleanup_paired_preserved() {
    let items = vec![
        ConversationItem::user("run ls"),
        ConversationItem::assistant_tool_calls(vec![mk_call("toolu_paired")]),
        ConversationItem::tool_result("toolu_paired", "file.txt"),
    ];
    let cleaned = clean_orphaned_items(&items);
    assert_eq!(
        cleaned.len(),
        3,
        "all 3 items (user + paired call + result) should be preserved"
    );
    let ConversationItem::Assistant(a) = &cleaned[1] else {
        panic!("middle item must stay the assistant");
    };
    assert_eq!(a.tool_calls.len(), 1, "paired tool call survives");
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: orphan_cleanup_orphaned_function_call_removed (adapted)
#[test]
fn orphan_cleanup_orphaned_function_call_removed() {
    let items = vec![
        ConversationItem::user("run ls"),
        ConversationItem::assistant_tool_calls(vec![mk_call("toolu_orphan")]),
        // No matching ToolResult
    ];
    let cleaned = clean_orphaned_items(&items);
    assert_eq!(
        cleaned.len(),
        1,
        "orphaned tool call is removed; the call-only assistant item carries nothing wire-visible"
    );
    assert!(matches!(cleaned[0], ConversationItem::User(_)));
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: orphan_cleanup_orphaned_local_shell_call_removed (re-derived)
/// Re-derived for grok: the port source's LocalShellCall kind has no grok
/// analogue (grok's BackendToolCall maps to text, never tool_use), so the row
/// becomes "Assistant.tool_call with no ToolResult item" inside a longer
/// history: the orphaned assistant drops, the neighbours survive.
#[test]
fn orphan_cleanup_orphaned_tool_call_removed_among_survivors() {
    let items = vec![
        ConversationItem::user("run ls"),
        ConversationItem::assistant_tool_calls(vec![mk_call("shell_orphan")]),
        ConversationItem::assistant("done"),
    ];
    let cleaned = clean_orphaned_items(&items);
    assert_eq!(cleaned.len(), 2, "only the orphaned-call assistant drops");
    assert!(matches!(cleaned[0], ConversationItem::User(_)));
    let ConversationItem::Assistant(a) = &cleaned[1] else {
        panic!("the text assistant must survive");
    };
    assert_eq!(a.content.as_ref(), "done");
    assert!(a.tool_calls.is_empty());
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: orphan_cleanup_mixed_only_orphan_removed (adapted)
#[test]
fn orphan_cleanup_mixed_only_orphan_removed() {
    let items = vec![
        // Paired call + orphaned call in one assistant turn
        ConversationItem::assistant_tool_calls(vec![mk_call("toolu_good"), mk_call("toolu_bad")]),
        // Paired output
        ConversationItem::tool_result("toolu_good", "ok"),
        // Orphaned output (no call)
        ConversationItem::tool_result("toolu_stray", "stray"),
    ];
    let cleaned = clean_orphaned_items(&items);
    // Keep: assistant (only toolu_good), tool_result(toolu_good).
    // Drop: toolu_bad call, tool_result(toolu_stray).
    assert_eq!(cleaned.len(), 2, "only paired items should remain");
    let ConversationItem::Assistant(a) = &cleaned[0] else {
        panic!("first survivor must be the assistant");
    };
    assert_eq!(a.tool_calls.len(), 1);
    assert_eq!(a.tool_calls[0].id.as_ref(), "toolu_good");
    let ConversationItem::ToolResult(t) = &cleaned[1] else {
        panic!("second survivor must be the paired result");
    };
    assert_eq!(t.tool_call_id, "toolu_good");
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: orphan_cleanup_orphaned_output_removed (re-derived)
/// Re-derived for grok: "ToolResult whose id matches no tool_call" (the port
/// source row had no leading message to anchor on).
#[test]
fn orphan_cleanup_orphaned_output_removed() {
    let items = vec![
        ConversationItem::user("hello"),
        ConversationItem::tool_result("toolu_no_call", "output"),
    ];
    let cleaned = clean_orphaned_items(&items);
    assert_eq!(
        cleaned.len(),
        1,
        "orphaned ToolResult (id matches no tool_call) is removed"
    );
    assert!(matches!(cleaned[0], ConversationItem::User(_)));
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: orphan_cleanup_integration_with_translation (adapted)
#[test]
fn orphan_cleanup_integration_with_translation() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("do it"),
        // Orphaned call — stripped before translation
        ConversationItem::assistant_tool_calls(vec![mk_call("toolu_gone")]),
    ]);
    let msgs = build_messages_request(&req);
    assert_eq!(
        msgs.messages().len(),
        1,
        "after orphan removal only the user message survives"
    );
    assert!(matches!(
        msgs.messages()[0].role,
        crate::messages::MessageRole::User
    ));
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s021_adjacent_pair_preserved (adapted)
#[test]
fn s021_adjacent_pair_preserved() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("do it"),
        ConversationItem::assistant_tool_calls(vec![mk_call("tc1")]),
        ConversationItem::tool_result("tc1", "files"),
    ]);
    let msgs = build_messages_request(&req);
    let asst_idx = msgs
        .messages()
        .iter()
        .position(|m| {
            matches!(
                &m.content,
                crate::messages::MessageContent::Blocks(b)
                    if b.iter().any(|x| matches!(x, crate::messages::ContentBlock::ToolUse { .. }))
            )
        })
        .expect("must have an assistant message with tool_use");
    let next = &msgs.messages()[asst_idx + 1];
    assert!(matches!(next.role, crate::messages::MessageRole::User));
    let crate::messages::MessageContent::Blocks(blocks) = &next.content else {
        panic!("tool result message must carry blocks");
    };
    assert!(
        blocks
            .iter()
            .any(|b| matches!(b, crate::messages::ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "tc1")),
        "adjacent tool_result tc1 must survive"
    );
    assert_adjacency_invariant(msgs.messages());
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s021_non_adjacent_tool_use_stripped (adapted)
#[test]
fn s021_non_adjacent_tool_use_stripped() {
    // tool_use in assistant[1]; a user text message intervenes before the
    // tool_result, so neither side is adjacent — both are stripped and the
    // emptied messages removed.
    let mut messages = vec![
        m_user(vec![m_text("go")]),
        m_assistant(vec![m_tool_use("tc1")]),
        m_user(vec![m_text("ack")]),
        m_assistant(vec![m_text("done")]),
        m_user(vec![m_tool_result("tc1")]),
    ];
    clean_orphaned_blocks_by_adjacency(&mut messages);
    // tool_use tc1 is non-adjacent (a user text message intervenes) and the
    // tool_result has no adjacent preceding assistant tool_use: both blocks
    // are stripped, both emptied messages removed — user("go"), user("ack")
    // and the text assistant survive.
    assert_eq!(
        messages.len(),
        3,
        "the two emptied messages are removed: {messages:?}"
    );
    assert!(matches!(
        messages[0].role,
        crate::messages::MessageRole::User
    ));
    assert!(matches!(
        messages[1].role,
        crate::messages::MessageRole::User
    ));
    let crate::messages::MessageContent::Blocks(blocks) = &messages[2].content else {
        panic!();
    };
    assert!(
        blocks.iter().any(
            |b| matches!(b, crate::messages::ContentBlock::Text { text, .. } if text == "done")
        ),
        "the intervening text assistant survives: {blocks:?}"
    );
    for (i, m) in messages.iter().enumerate() {
        if let crate::messages::MessageContent::Blocks(b) = &m.content {
            for block in b {
                assert!(
                    !matches!(
                        block,
                        crate::messages::ContentBlock::ToolUse { .. }
                            | crate::messages::ContentBlock::ToolResult { .. }
                    ),
                    "non-adjacent tool blocks must be stripped (messages[{i}]): {block:?}"
                );
            }
        }
    }
    assert_adjacency_invariant(&messages);
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s021_parallel_calls_split_by_normalization (adapted)
#[test]
fn s021_parallel_calls_split_by_normalization() {
    // Parallel tool calls split into separate assistant/user pairs: every pair
    // is adjacent, so all survive.
    let mut messages = vec![
        m_user(vec![m_text("do both")]),
        m_assistant(vec![m_tool_use("tcA")]),
        m_user(vec![m_tool_result("tcA")]),
        m_assistant(vec![m_tool_use("tcB")]),
        m_user(vec![m_tool_result("tcB")]),
    ];
    clean_orphaned_blocks_by_adjacency(&mut messages);
    assert_eq!(messages.len(), 5, "both adjacent pairs survive");
    assert_adjacency_invariant(&messages);
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s021_mixed_assistant_keeps_text_strips_orphan_tool_use (adapted)
#[test]
fn s021_mixed_assistant_keeps_text_strips_orphan_tool_use() {
    let mut messages = vec![
        m_user(vec![m_text("go")]),
        m_assistant(vec![m_text("thinking..."), m_tool_use("tc1")]),
        // Next message is user text, not a tool_result
        m_user(vec![m_text("nevermind")]),
    ];
    clean_orphaned_blocks_by_adjacency(&mut messages);
    assert_eq!(messages.len(), 3);
    let crate::messages::MessageContent::Blocks(blocks) = &messages[1].content else {
        panic!();
    };
    assert_eq!(blocks.len(), 1, "only the text block survives");
    assert!(matches!(
        blocks[0],
        crate::messages::ContentBlock::Text { .. }
    ));
    assert_adjacency_invariant(&messages);
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s021_e2e_resume_parallel_calls_aborted (adapted)
#[test]
fn s021_e2e_resume_parallel_calls_aborted() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("run both"),
        ConversationItem::assistant_tool_calls(vec![mk_call("tcA")]),
        ConversationItem::tool_result("tcA", "aborted"),
        ConversationItem::assistant_tool_calls(vec![mk_call("tcB")]),
        ConversationItem::tool_result("tcB", "aborted"),
    ]);
    let msgs = build_messages_request(&req);
    // user("run both") -> asst(tcA) -> user(tcA) -> asst(tcB) -> user(tcB)
    let roles: Vec<&str> = msgs
        .messages()
        .iter()
        .map(|m| match m.role {
            crate::messages::MessageRole::User => "user",
            crate::messages::MessageRole::Assistant => "assistant",
        })
        .collect();
    assert_eq!(
        roles,
        vec!["user", "assistant", "user", "assistant", "user"],
        "all paired turns survive: {roles:?}"
    );
    assert_adjacency_invariant(msgs.messages());
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s021_empty_messages_removed_after_stripping (adapted)
#[test]
fn s021_empty_messages_removed_after_stripping() {
    let mut messages = vec![
        m_assistant(vec![m_tool_use("tc1")]),
        // Not a user message, so tool_use tc1 has no adjacent result
        m_assistant(vec![m_text("oops")]),
    ];
    clean_orphaned_blocks_by_adjacency(&mut messages);
    assert_eq!(messages.len(), 1, "the emptied first message is removed");
    let crate::messages::MessageContent::Blocks(blocks) = &messages[0].content else {
        panic!();
    };
    assert!(
        blocks.iter().any(
            |b| matches!(b, crate::messages::ContentBlock::Text { text, .. } if text == "oops")
        )
    );
}

// Dropped with reason (spec §3(a)): `test_orphaned_tool_search_call_stripped`
// (wire.rs:3027) — grok's ConversationItem has no tool-search kind (Assistant
// tool_calls only; BackendToolCall maps to text, never tool_use), so there is
// no tool-search analogue to strip. Re-audit if a tool-search seam lands.

/// A1 property test: for any input, the post-build messages array satisfies
/// the adjacency invariant — every tool_use id has a matching tool_result in
/// the immediately following user message, and vice versa. Deterministic
/// pseudo-random fuzz over the item alphabet with a small id pool so pairing,
/// orphaning, and interleaving all occur.
#[test]
fn messages_wire_satisfies_adjacency_invariant_for_any_input() {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let next = |s: &mut u64| -> u64 {
        *s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *s >> 31
    };
    for _ in 0..4000 {
        let mut items: Vec<ConversationItem> = Vec::new();
        let n_items = (next(&mut state) % 8) as usize;
        for _ in 0..n_items {
            match next(&mut state) % 5 {
                0 => items.push(ConversationItem::user("u")),
                1 => {
                    let n = 1 + (next(&mut state) % 3) as usize;
                    items.push(ConversationItem::assistant_tool_calls(
                        (0..n)
                            .map(|_| mk_call(&format!("id_{}", next(&mut state) % 4)))
                            .collect(),
                    ));
                }
                2 => items.push(ConversationItem::assistant("a")),
                3 => {
                    let item = crate::synthesized_reasoning_item("think");
                    let signed = next(&mut state) % 2 == 0;
                    items.push(ConversationItem::Reasoning(
                        if signed {
                            crate::rs::ReasoningItem {
                                encrypted_content: Some("sig".to_string()),
                                ..item
                            }
                        } else {
                            item
                        }
                        .into(),
                    ));
                }
                _ => items.push(ConversationItem::tool_result(
                    format!("id_{}", next(&mut state) % 4),
                    "out",
                )),
            }
        }
        let req = ConversationRequest::from_items(items).with_model("fuzz-model");
        let msgs = build_messages_request(&req);
        match check_adjacency_invariant(msgs.messages()) {
            Ok(()) => {}
            Err(err) => panic!(
                "items={:?} messages={:?}: {err}",
                req.items,
                msgs.messages()
            ),
        }
    }
}

// ============================================================================
// (b) Thinking replay rule — three-part strip (spec rule 2, xli S-031)
// ============================================================================

fn mk_reasoning(text: &str, signature: Option<&str>) -> ConversationItem {
    let mut item = crate::synthesized_reasoning_item(text);
    item.encrypted_content = signature.map(str::to_string);
    ConversationItem::Reasoning(item.into())
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: test_thinking_stripped_from_earlier_assistant_messages (adapted)
#[test]
fn test_thinking_stripped_from_earlier_assistant_messages() {
    // Turn 1: user -> thinking + tool_use -> tool_result
    // Turn 2: user -> thinking + text (latest)
    let mut req = ConversationRequest::from_items(vec![
        ConversationItem::user("First question"),
        mk_reasoning("Old thinking", Some("old_sig")),
        ConversationItem::assistant_tool_calls(vec![mk_call("toolu_01")]),
        ConversationItem::tool_result("toolu_01", "files"),
        ConversationItem::user("Second question"),
        mk_reasoning("Latest thinking", Some("latest_sig")),
        ConversationItem::assistant("Final answer"),
    ]);
    req.thinking_replay = Some("off".to_string());
    let msgs = build_messages_request(&req);

    // First assistant message: thinking stripped, only tool_use remains
    let first_assistant = msgs
        .messages()
        .iter()
        .find(|m| {
            matches!(
                &m.content,
                crate::messages::MessageContent::Blocks(b)
                    if b.iter().any(|x| matches!(x, crate::messages::ContentBlock::ToolUse { .. }))
            )
        })
        .expect("should have an assistant message with tool_use");
    let crate::messages::MessageContent::Blocks(blocks) = &first_assistant.content else {
        panic!();
    };
    for block in blocks {
        assert!(
            !matches!(block, crate::messages::ContentBlock::Thinking { .. }),
            "thinking should be stripped from earlier assistant messages: {blocks:?}"
        );
    }

    // Last assistant message keeps its (verbatim, signed) thinking
    let last_assistant = msgs
        .messages()
        .iter()
        .rfind(|m| matches!(m.role, crate::messages::MessageRole::Assistant))
        .unwrap();
    let crate::messages::MessageContent::Blocks(blocks) = &last_assistant.content else {
        panic!();
    };
    let thinking = blocks
        .iter()
        .find(|b| matches!(b, crate::messages::ContentBlock::Thinking { .. }))
        .expect("latest assistant message must keep its thinking block");
    let crate::messages::ContentBlock::Thinking { signature, .. } = thinking else {
        panic!();
    };
    assert_eq!(signature, "latest_sig");
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: test_empty_assistant_messages_removed_after_stripping (adapted)
#[test]
fn test_empty_assistant_messages_removed_after_stripping() {
    // An assistant message that contains ONLY a thinking block (non-latest)
    // is emptied by the strip and removed entirely.
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("Q1"),
        mk_reasoning("Only thinking, no text", Some("sig_only_think")),
        // No assistant text follows — this creates an assistant msg with only thinking
        ConversationItem::user("Q2"),
        ConversationItem::assistant("A2"),
    ]);
    let msgs = build_messages_request(&req);
    for (i, msg) in msgs.messages().iter().enumerate() {
        if matches!(msg.role, crate::messages::MessageRole::Assistant) {
            let crate::messages::MessageContent::Blocks(blocks) = &msg.content else {
                continue;
            };
            assert!(
                !blocks.is_empty(),
                "assistant messages emptied by the strip must be removed (messages[{i}])"
            );
        }
    }
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: test_single_assistant_message_thinking_preserved (adapted)
#[test]
fn test_single_assistant_message_thinking_preserved() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("Hello"),
        mk_reasoning("The only thinking block", Some("sig_only")),
        ConversationItem::assistant("Answer"),
    ]);
    let msgs = build_messages_request(&req);
    let last = msgs
        .messages()
        .iter()
        .rfind(|m| matches!(m.role, crate::messages::MessageRole::Assistant))
        .expect("assistant message must exist");
    let crate::messages::MessageContent::Blocks(blocks) = &last.content else {
        panic!();
    };
    let thinking = blocks
        .iter()
        .find(|b| matches!(b, crate::messages::ContentBlock::Thinking { .. }))
        .expect("single assistant message must keep its thinking block");
    let crate::messages::ContentBlock::Thinking { thinking, .. } = thinking else {
        panic!();
    };
    assert_eq!(thinking, "The only thinking block");
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: test_opus47_empty_thinking_with_signature_dropped (adapted)
/// S-OPUS47-EMPTY-THINKING regression: a persisted reasoning item whose text is
/// empty but whose signature is present (the opus47 shape) must be dropped
/// entirely from the latest assistant message — a signature-only block cannot
/// be replayed.
#[test]
fn test_opus47_empty_thinking_with_signature_dropped() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::Reasoning(
            crate::rs::ReasoningItem {
                id: Some(String::new()),
                summary: Vec::new(),
                content: None,
                encrypted_content: Some("Er4CCmUIDhACGAIqQMQHBF5Vrealsig==".to_string()),
                status: None,
            }
            .into(),
        ),
        ConversationItem::assistant("Real reply"),
    ]);
    let msgs = build_messages_request(&req);
    // Both items coalesce into one assistant message; the empty-thinking
    // block must be absent so only the text block survives.
    let last = msgs
        .messages()
        .iter()
        .rfind(|m| matches!(m.role, crate::messages::MessageRole::Assistant))
        .expect("assistant message must exist");
    let crate::messages::MessageContent::Blocks(blocks) = &last.content else {
        panic!();
    };
    for block in blocks {
        assert!(
            !matches!(
                block,
                crate::messages::ContentBlock::Thinking { .. }
                    | crate::messages::ContentBlock::RedactedThinking { .. }
            ),
            "signature-only thinking block must be dropped: {block:?}"
        );
    }
    assert!(
        blocks.iter().any(|b| matches!(b, crate::messages::ContentBlock::Text { text, .. } if text == "Real reply")),
        "real assistant text must survive: {blocks:?}"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: test_fallback_when_no_raw_wire_block (re-derived)
/// Re-derived for grok: V1 has no raw_wire_block storage (spec D3), so grok's
/// untrustworthy class is the unsigned block — thinking text without a
/// signature. As the latest assistant message it would fail Anthropic's
/// `thinking blocks ... cannot be modified` check, so it must be stripped
/// while the real assistant content survives.
#[test]
fn test_unsigned_thinking_stripped_from_latest_assistant() {
    let req = ConversationRequest::from_items(vec![
        mk_reasoning("Reconstructed text", None),
        ConversationItem::assistant("Final answer"),
    ]);
    let msgs = build_messages_request(&req);
    let last = msgs
        .messages()
        .iter()
        .rfind(|m| matches!(m.role, crate::messages::MessageRole::Assistant))
        .expect("assistant message must exist");
    let crate::messages::MessageContent::Blocks(blocks) = &last.content else {
        panic!();
    };
    assert!(
        blocks.iter().all(|b| {
            !matches!(
                b,
                crate::messages::ContentBlock::Thinking { .. }
                    | crate::messages::ContentBlock::RedactedThinking { .. }
            )
        }),
        "unsigned thinking must be stripped from the latest assistant: {blocks:?}"
    );
    assert!(
        blocks.iter().any(|b| matches!(b, crate::messages::ContentBlock::Text { text, .. } if text == "Final answer")),
        "real assistant text must survive: {blocks:?}"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: test_reconstructed_thinking_stripped_from_latest_assistant (re-derived)
/// Re-derived for grok: a lone unsigned Reasoning item lands as the latest
/// assistant message. Its thinking block is stripped and the emptied
/// assistant message is removed entirely.
#[test]
fn test_unsigned_reasoning_only_latest_assistant_removed() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q"),
        mk_reasoning("Deep thoughts", None),
    ]);
    let msgs = build_messages_request(&req);
    for (i, msg) in msgs.messages().iter().enumerate() {
        if let crate::messages::MessageContent::Blocks(blocks) = &msg.content {
            for block in blocks {
                assert!(
                    !matches!(
                        block,
                        crate::messages::ContentBlock::Thinking { .. }
                            | crate::messages::ContentBlock::RedactedThinking { .. }
                    ),
                    "unsigned thinking must not reach the wire (messages[{i}]): {block:?}"
                );
            }
        }
    }
    assert!(
        !msgs
            .messages()
            .iter()
            .any(|m| matches!(m.role, crate::messages::MessageRole::Assistant)),
        "the emptied assistant message must be removed: {:#?}",
        msgs.messages()
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: test_raw_thinking_survives_but_reconstructed_dropped_in_latest (re-derived)
/// Re-derived for grok: the port source's raw-vs-reconstructed distinction
/// has no grok V1 counterpart (no raw_wire_block, spec D3). grok's trust
/// signal is completeness: a thinking block survives the latest assistant
/// only as a verbatim (text, signature) pair. Mixed blocks: the complete
/// pair survives, the unsigned one is dropped.
#[test]
fn test_verbatim_pair_survives_but_unsigned_dropped_in_latest() {
    let req = ConversationRequest::from_items(vec![
        mk_reasoning("RAW verbatim thinking", Some("RawSignature==")),
        mk_reasoning("reconstructed thinking", None),
    ]);
    let msgs = build_messages_request(&req);
    let last = msgs
        .messages()
        .iter()
        .rfind(|m| matches!(m.role, crate::messages::MessageRole::Assistant))
        .expect("assistant message must exist");
    let crate::messages::MessageContent::Blocks(blocks) = &last.content else {
        panic!();
    };
    let thinking: Vec<&crate::messages::ContentBlock> = blocks
        .iter()
        .filter(|b| matches!(b, crate::messages::ContentBlock::Thinking { .. }))
        .collect();
    assert_eq!(
        thinking.len(),
        1,
        "only the complete (text, signature) pair must survive: {blocks:?}"
    );
    let crate::messages::ContentBlock::Thinking {
        thinking,
        signature,
    } = thinking[0]
    else {
        panic!();
    };
    assert_eq!(thinking, "RAW verbatim thinking");
    assert_eq!(signature, "RawSignature==");
}

// ============================================================================
// (b-2) .108.1 (apex-ayl.108.1) — thinking REPLAY (all-older verbatim,
//       msgw-108.1-sdd.md §4.1) + R8 look-ahead (ADJ-2). Unit RED lane:
//       A6 tests 1-4, 6, 11. Staged (compile-RED on the 2-arg
//       strip_thinking_blocks + `thinking_replay` field): 5, 8-10. Test 7
//       (re-pin) keeps its current body pre-cut per §5 step 1.
// ============================================================================

fn replay_json_messages(req: &ConversationRequest) -> Vec<serde_json::Value> {
    let json = serde_json::to_value(build_messages_request(req)).unwrap();
    json["messages"].as_array().cloned().unwrap_or_default()
}

fn replay_assistant_blocks(messages: &[serde_json::Value]) -> Vec<Vec<serde_json::Value>> {
    messages
        .iter()
        .filter(|m| m["role"] == "assistant")
        .map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .collect()
}

// Direct-strip test helpers (A6 tests 8-10): build `Message`/`ContentBlock`
// values to exercise `strip_thinking_blocks` in isolation (no
// ConversationRequest).
fn replay_msg(
    role: crate::messages::MessageRole,
    blocks: Vec<crate::messages::ContentBlock>,
) -> crate::messages::Message {
    crate::messages::Message {
        role,
        content: crate::messages::MessageContent::Blocks(blocks),
    }
}
fn rtext(s: &str) -> crate::messages::ContentBlock {
    crate::messages::ContentBlock::Text {
        text: s.to_string(),
        citations: crate::presence::WirePresence::missing(),
        cache_control: None,
    }
}
fn rthink(thinking: &str, signature: &str) -> crate::messages::ContentBlock {
    crate::messages::ContentBlock::Thinking {
        thinking: thinking.to_string(),
        signature: signature.to_string(),
    }
}
fn rredact(data: &str) -> crate::messages::ContentBlock {
    crate::messages::ContentBlock::RedactedThinking {
        data: data.to_string(),
    }
}

/// .108.1 A6 test 1 (RED pre-cut — the signed older pair is stripped today):
/// default (`thinking_replay` unset = None) replays the OLDER assistant's
/// signed (thinking, signature) pair VERBATIM — content[0] = the stored pair
/// byte-identical, content[1] = the text, order preserved; the latest arm is
/// unchanged.
#[test]
fn test_older_signed_thinking_replayed_verbatim() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("old-think-A", Some("sig-A")),
        ConversationItem::assistant("a1"),
        ConversationItem::user("q2"),
        mk_reasoning("latest-think-B", Some("sig-B")),
        ConversationItem::assistant("a2"),
    ]);
    let msgs = replay_assistant_blocks(&replay_json_messages(&req));
    assert_eq!(msgs.len(), 2, "two assistant messages expected");
    let (older, latest) = (&msgs[0], &msgs[1]);
    assert_eq!(
        older.len(),
        2,
        "older assistant keeps the verbatim thinking pair + text: {older:?}"
    );
    assert_eq!(
        older[0]["type"], "thinking",
        "older content[0] must be the verbatim pair: {older:?}"
    );
    assert_eq!(older[0]["thinking"], "old-think-A");
    assert_eq!(older[0]["signature"], "sig-A");
    assert_eq!(older[1]["type"], "text");
    assert_eq!(older[1]["text"], "a1");
    let thinking = latest
        .iter()
        .find(|b| b["type"] == "thinking")
        .expect("latest arm keeps its thinking: {latest:?}");
    assert_eq!(thinking["thinking"], "latest-think-B");
    assert_eq!(thinking["signature"], "sig-B");
}

/// .108.1 A6 test 2 (GUARD — the cap branch output identity): an older signed
/// pair whose item estimate exceeds the 100k cap (450,000-char signature ≈
/// 112.5k, C9) is DROPPED at the older position while the message itself is
/// retained (it has a non-thinking block); the latest arm is unchanged.
#[test]
fn test_older_thinking_over_cap_dropped() {
    let over_cap_sig = "x".repeat(450_000);
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("old-think-A", Some(over_cap_sig.as_str())),
        ConversationItem::assistant("a1"),
        ConversationItem::user("q2"),
        mk_reasoning("latest-think-B", Some("sig-B")),
        ConversationItem::assistant("a2"),
    ]);
    let msgs = replay_assistant_blocks(&replay_json_messages(&req));
    assert_eq!(msgs.len(), 2, "two assistant messages expected");
    let (older, latest) = (&msgs[0], &msgs[1]);
    assert!(
        older.iter().all(|b| b["type"] != "thinking"),
        "over-cap older pair must be dropped: {older:?}"
    );
    assert!(
        older
            .iter()
            .any(|b| b["type"] == "text" && b["text"] == "a1"),
        "the older message is retained (non-thinking block): {older:?}"
    );
    let thinking = latest
        .iter()
        .find(|b| b["type"] == "thinking")
        .expect("latest arm keeps its thinking: {latest:?}");
    assert_eq!(thinking["signature"], "sig-B");
}

/// .108.1 A6 test 3 (GUARD — regression pin): an UNSIGNED older thinking
/// block is dropped at the older position (replay requires the signed
/// verbatim pair); the text survives; the latest arm is unchanged.
#[test]
fn test_older_thinking_unsigned_dropped() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("old-think-A", None),
        ConversationItem::assistant("a1"),
        ConversationItem::user("q2"),
        mk_reasoning("latest-think-B", Some("sig-B")),
        ConversationItem::assistant("a2"),
    ]);
    let msgs = replay_assistant_blocks(&replay_json_messages(&req));
    assert_eq!(msgs.len(), 2, "two assistant messages expected");
    let (older, latest) = (&msgs[0], &msgs[1]);
    assert!(
        older.iter().all(|b| b["type"] != "thinking"),
        "unsigned older thinking must be dropped: {older:?}"
    );
    assert!(
        older
            .iter()
            .any(|b| b["type"] == "text" && b["text"] == "a1"),
        "the older message is retained: {older:?}"
    );
    assert!(
        latest
            .iter()
            .any(|b| b["type"] == "thinking" && b["signature"] == "sig-B"),
        "latest arm unchanged: {latest:?}"
    );
}

/// .108.1 A6 test 4 (GUARD — regression pin, the opus47 shape at the older
/// position): a signature-only block (empty thinking text, signature present)
/// is dropped — there is nothing to replay; the text survives; the latest arm
/// is unchanged.
#[test]
fn test_older_thinking_signature_only_dropped() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("", Some("sig-A")),
        ConversationItem::assistant("a1"),
        ConversationItem::user("q2"),
        mk_reasoning("latest-think-B", Some("sig-B")),
        ConversationItem::assistant("a2"),
    ]);
    let msgs = replay_assistant_blocks(&replay_json_messages(&req));
    assert_eq!(msgs.len(), 2, "two assistant messages expected");
    let (older, latest) = (&msgs[0], &msgs[1]);
    assert!(
        older.iter().all(|b| b["type"] != "thinking"),
        "signature-only older block must be dropped: {older:?}"
    );
    assert!(
        older
            .iter()
            .any(|b| b["type"] == "text" && b["text"] == "a1"),
        "the older message is retained: {older:?}"
    );
    assert!(
        latest
            .iter()
            .any(|b| b["type"] == "thinking" && b["signature"] == "sig-B"),
        "latest arm unchanged: {latest:?}"
    );
}

/// .108.1 A6 test 6 (GUARD — ADJ-2): an older Reasoning whose OWNING (forward)
/// assistant carries a mismatched model_id is suppressed at translation and
/// replay must never resurrect it. The shape is suppressed under BOTH the
/// carried-flag (preceding-assistant) and the forward-owner semantics: the
/// preceding assistant is mismatched too.
#[test]
fn test_r8_suppressed_thinking_not_replayed() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        ConversationItem::assistant_with_model("a0", "old-model"),
        ConversationItem::user("q2"),
        mk_reasoning("old-think-R", Some("sig-R")),
        ConversationItem::assistant_with_model("a1", "old-model"),
        ConversationItem::user("q3"),
        mk_reasoning("latest-think-L", Some("sig-L")),
        ConversationItem::assistant("a2"),
    ])
    .with_model("new-model");
    let msgs = replay_assistant_blocks(&replay_json_messages(&req));
    let a1 = msgs
        .iter()
        .find(|blocks| {
            blocks
                .iter()
                .any(|b| b["type"] == "text" && b["text"] == "a1")
        })
        .expect("the owning (a1) assistant message");
    assert!(
        a1.iter().all(|b| b["type"] != "thinking"),
        "mismatched-owner reasoning must stay suppressed (replay never resurrects it): {a1:?}"
    );
    assert!(
        a1.iter().any(|b| b["type"] == "text" && b["text"] == "a1"),
        "the portable text stands: {a1:?}"
    );
}

/// .108.1 A6 test 11 (RED pre-cut on BOTH faces — ADJ-2): (i) the
/// era-leading foreign Reasoning (NO preceding assistant; forward owner = an
/// old-model assistant) escapes the carried flag's init today ⇒ present on
/// the latest verbatim arm — post-cut the forward-owner rule suppresses it;
/// (ii) the new-era-first Reasoning (preceding assistant = old model, forward
/// owner = the request model) is over-suppressed by the stale carried flag
/// today ⇒ absent — post-cut it rides.
#[test]
fn test_r8_lookahead_era_boundaries() {
    // Face (i) — era-leading foreign (no preceding assistant).
    let req_i = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("era-foreign", Some("sig-F")),
        ConversationItem::assistant_with_model("a-old", "old-model"),
    ])
    .with_model("new-model");
    let msgs_i = replay_assistant_blocks(&replay_json_messages(&req_i));
    assert_eq!(msgs_i.len(), 1, "one assistant message expected");

    // Face (ii) — new-era-first (preceding = non-Claude, forward owner = the
    // Claude request model). The forward owner is Claude, so the block is
    // forwarded; a carried preceding-owner flag would suppress it.
    let req_ii = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("era-foreign-2", Some("sig-F2")),
        ConversationItem::assistant_with_model("a-old-2", "old-model"),
        ConversationItem::user("q2"),
        mk_reasoning("new-era-first", Some("sig-N")),
        ConversationItem::assistant_with_model("a-new-2", "claude-sonnet-5"),
    ])
    .with_model("claude-sonnet-5");
    let msgs_ii = replay_assistant_blocks(&replay_json_messages(&req_ii));
    assert_eq!(msgs_ii.len(), 2, "two assistant messages expected");
    let latest_ii = msgs_ii.last().expect("latest assistant message");

    let mut failures = Vec::new();
    if msgs_i[0].iter().any(|b| b["type"] == "thinking") {
        failures.push(format!(
            "face (i): era-leading foreign reasoning (forward owner = old model) must be suppressed: {:?}",
            msgs_i[0]
        ));
    }
    match latest_ii.iter().find(|b| b["type"] == "thinking") {
        None => failures.push(format!(
            "face (ii): new-era-first reasoning (forward owner = request model) must ride: {latest_ii:?}"
        )),
        Some(thinking) => {
            assert_eq!(thinking["thinking"], "new-era-first");
            assert_eq!(thinking["signature"], "sig-N");
        }
    }
    assert!(
        failures.is_empty(),
        "R8 look-ahead era boundaries violated:\n{}",
        failures.join("\n")
    );
}

/// .108.1 A6 test 5 (the `thinking_replay = "off"` operator switch): the
/// explicit knob re-arms the LEGACY one-request strip — the OLDER signed pair
/// is DROPPED (not replayed); the message is retained (non-thinking block);
/// the latest arm keeps its verbatim pair.
#[test]
fn test_thinking_replay_off_switch() {
    let mut req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("old-think-A", Some("sig-A")),
        ConversationItem::assistant("a1"),
        ConversationItem::user("q2"),
        mk_reasoning("latest-think-B", Some("sig-B")),
        ConversationItem::assistant("a2"),
    ]);
    req.thinking_replay = Some("off".to_string());
    let msgs = replay_assistant_blocks(&replay_json_messages(&req));
    assert_eq!(msgs.len(), 2, "two assistant messages expected");
    let (older, latest) = (&msgs[0], &msgs[1]);
    assert!(
        older.iter().all(|b| b["type"] != "thinking"),
        "off switch drops the older signed pair (legacy strip): {older:?}"
    );
    assert!(
        older
            .iter()
            .any(|b| b["type"] == "text" && b["text"] == "a1"),
        "the older message text survives the strip: {older:?}"
    );
    let thinking = latest
        .iter()
        .find(|b| b["type"] == "thinking")
        .expect("latest arm keeps its thinking: {latest:?}");
    assert_eq!(thinking["signature"], "sig-B");
}

/// .108.1 A6 test 8 (direct strip, replay arm): an OLDER assistant carrying a
/// signed pair + a non-empty `RedactedThinking` rides BOTH verbatim — the
/// redacted `data` is byte-identical (ADJ-1: the docs mandate the echo; never
/// dropped). The latest arm is unchanged.
#[test]
fn test_older_redacted_thinking_replayed_verbatim() {
    let mut msgs = vec![
        replay_msg(crate::messages::MessageRole::User, vec![rtext("q1")]),
        replay_msg(
            crate::messages::MessageRole::Assistant,
            vec![
                rthink("old-think-A", "sig-A"),
                rredact("redacted-X"),
                rtext("a1"),
            ],
        ),
        replay_msg(crate::messages::MessageRole::User, vec![rtext("q2")]),
        replay_msg(
            crate::messages::MessageRole::Assistant,
            vec![rthink("latest-think-B", "sig-B"), rtext("a2")],
        ),
    ];
    strip_thinking_blocks(&mut msgs, true);
    let older = msgs
        .iter()
        .find(|m| {
            matches!(
                &m.content,
                crate::messages::MessageContent::Blocks(b)
                    if b.iter().any(|x| matches!(x, crate::messages::ContentBlock::Text { text, .. } if text.as_str() == "a1"))
            )
        })
        .expect("older assistant retained");
    let crate::messages::MessageContent::Blocks(blocks) = &older.content else {
        panic!();
    };
    let crate::messages::ContentBlock::RedactedThinking { data } = blocks
        .iter()
        .find(|b| matches!(b, crate::messages::ContentBlock::RedactedThinking { .. }))
        .expect("older redacted block must ride (ADJ-1): {blocks:?}")
    else {
        panic!();
    };
    assert_eq!(data, "redacted-X", "redacted data rides byte-identical");
    assert!(
        blocks.iter().any(|b| matches!(b, crate::messages::ContentBlock::Thinking { signature, .. } if signature.as_str() == "sig-A")),
        "older signed pair rides via the replay arm: {blocks:?}"
    );
}

/// .108.1 A6 test 9 (direct strip, latest arm — the ADJ-1 `:298` flip): the
/// LATEST assistant's non-empty `RedactedThinking` rides verbatim (pre-108.1
/// it was dropped at every position); an empty-`data` V1 dead shape is still
/// dropped at the latest arm.
#[test]
fn test_latest_redacted_thinking_replayed_verbatim() {
    let mut msgs = vec![
        replay_msg(crate::messages::MessageRole::User, vec![rtext("q1")]),
        replay_msg(
            crate::messages::MessageRole::Assistant,
            vec![rredact("redacted-L"), rredact(""), rtext("a1")],
        ),
    ];
    strip_thinking_blocks(&mut msgs, true);
    let latest = msgs
        .iter()
        .rfind(|m| matches!(m.role, crate::messages::MessageRole::Assistant))
        .expect("latest assistant retained");
    let crate::messages::MessageContent::Blocks(blocks) = &latest.content else {
        panic!();
    };
    let redacted: Vec<&str> = blocks
        .iter()
        .filter_map(|b| match b {
            crate::messages::ContentBlock::RedactedThinking { data } => Some(data.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        redacted,
        vec!["redacted-L"],
        "non-empty latest redacted rides; the empty-`data` V1 dead shape is dropped: {blocks:?}"
    );
}

/// .108.1 A6 test 10 (direct strip, cap-gate else-branch): an OLDER assistant
/// whose signed pair pushes the item estimate over the 100k cap (450,000-char
/// signature ≈ 112.5k, C9) has the PAIR dropped by the cap branch, but its
/// non-empty `RedactedThinking` STILL rides (no cap branch for redacted — ADJ-1).
#[test]
fn test_older_redacted_thinking_over_cap_retained() {
    let over_cap_sig = "x".repeat(450_000);
    let mut msgs = vec![
        replay_msg(crate::messages::MessageRole::User, vec![rtext("q1")]),
        replay_msg(
            crate::messages::MessageRole::Assistant,
            vec![
                rthink("old-think-A", &over_cap_sig),
                rredact("redacted-X"),
                rtext("a1"),
            ],
        ),
        replay_msg(crate::messages::MessageRole::User, vec![rtext("q2")]),
        replay_msg(crate::messages::MessageRole::Assistant, vec![rtext("a2")]),
    ];
    strip_thinking_blocks(&mut msgs, true);
    let older = msgs
        .iter()
        .find(|m| {
            matches!(
                &m.content,
                crate::messages::MessageContent::Blocks(b)
                    if b.iter().any(|x| matches!(x, crate::messages::ContentBlock::Text { text, .. } if text.as_str() == "a1"))
            )
        })
        .expect("older assistant retained");
    let crate::messages::MessageContent::Blocks(blocks) = &older.content else {
        panic!();
    };
    assert!(
        blocks
            .iter()
            .all(|b| !matches!(b, crate::messages::ContentBlock::Thinking { .. })),
        "over-cap older pair must be dropped by the cap branch: {blocks:?}"
    );
    let crate::messages::ContentBlock::RedactedThinking { data } = blocks
        .iter()
        .find(|b| matches!(b, crate::messages::ContentBlock::RedactedThinking { .. }))
        .expect("over-cap older redacted must STILL ride (no cap branch for redacted): {blocks:?}")
    else {
        panic!();
    };
    assert_eq!(data, "redacted-X");
}

// ============================================================================
// hs-fix-thinking-run (apex ruling 13 + ruling 14 item 3).
// Kept thinking is one oldest contiguous run. The open turn — every assistant
// message after the last real user message, including both D2 halves — is
// exempt. On Messages, R8 suppresses only a non-Claude owner.
// ============================================================================

fn thinking_run_by_text<'a>(
    assistants: &'a [Vec<serde_json::Value>],
    text: &str,
) -> &'a [serde_json::Value] {
    assistants
        .iter()
        .find(|blocks| {
            blocks
                .iter()
                .any(|b| b["type"] == "text" && b["text"] == text)
        })
        .unwrap_or_else(|| panic!("assistant message with text {text:?} missing: {assistants:?}"))
}

fn thinking_run_sig(blocks: &[serde_json::Value]) -> Option<&str> {
    blocks.iter().find_map(|b| {
        (b["type"] == "thinking")
            .then(|| b["signature"].as_str())
            .flatten()
    })
}

/// t1 (ruling 13): older A, oversize B, older C. The cap drops the oldest
/// run through B, so A and B lose thinking and C keeps its signed pair.
/// Per-message drop keeps A (RED at f8d726aa).
#[test]
fn thinking_run_t1_oversize_middle_drops_oldest_prefix() {
    let over_cap_sig = "x".repeat(450_000);
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("qA"),
        mk_reasoning("think-A", Some("sig-A")),
        ConversationItem::assistant("answer-A"),
        ConversationItem::user("qB"),
        mk_reasoning("think-B", Some(over_cap_sig.as_str())),
        ConversationItem::assistant("answer-B"),
        ConversationItem::user("qC"),
        mk_reasoning("think-C", Some("sig-C")),
        ConversationItem::assistant("answer-C"),
        ConversationItem::user("qOpen"),
        mk_reasoning("think-open", Some("sig-open")),
        ConversationItem::assistant("answer-open"),
    ]);
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let a = thinking_run_by_text(&assistants, "answer-A");
    let b = thinking_run_by_text(&assistants, "answer-B");
    let c = thinking_run_by_text(&assistants, "answer-C");
    let open = thinking_run_by_text(&assistants, "answer-open");
    assert!(
        a.iter().all(|block| block["type"] != "thinking"),
        "A is at or before the oversize drop point, so its thinking is out: {a:?}"
    );
    assert!(
        b.iter().all(|block| block["type"] != "thinking"),
        "oversize B drops its thinking: {b:?}"
    );
    assert!(
        b.iter()
            .any(|block| block["type"] == "text" && block["text"] == "answer-B"),
        "B itself is retained: {b:?}"
    );
    let c_thinking = c
        .iter()
        .find(|block| block["type"] == "thinking")
        .expect("C is after the drop point and keeps its signed pair");
    assert_eq!(c_thinking["thinking"], "think-C");
    assert_eq!(c_thinking["signature"], "sig-C");
    assert_eq!(
        thinking_run_sig(open),
        Some("sig-open"),
        "the open turn is not the drop point: {open:?}"
    );
}

/// The orphan rule (`has_non_thinking`) is the other per-message middle drop.
/// A thinking-only older message is k, so every assistant at or before it
/// loses thinking. A per-message drop keeps A.
#[test]
fn thinking_run_t1b_thinking_only_middle_drops_oldest_prefix() {
    let mut msgs = vec![
        replay_msg(crate::messages::MessageRole::User, vec![rtext("qA")]),
        replay_msg(
            crate::messages::MessageRole::Assistant,
            vec![rthink("think-A", "sig-A"), rtext("answer-A")],
        ),
        replay_msg(crate::messages::MessageRole::User, vec![rtext("qB")]),
        replay_msg(
            crate::messages::MessageRole::Assistant,
            vec![rthink("think-B", "sig-B")],
        ),
        replay_msg(crate::messages::MessageRole::User, vec![rtext("qC")]),
        replay_msg(
            crate::messages::MessageRole::Assistant,
            vec![rthink("think-C", "sig-C"), rtext("answer-C")],
        ),
        replay_msg(crate::messages::MessageRole::User, vec![rtext("qOpen")]),
        replay_msg(
            crate::messages::MessageRole::Assistant,
            vec![rtext("answer-open")],
        ),
    ];
    strip_thinking_blocks(&mut msgs, true);
    let a = msgs
        .iter()
        .find(|m| {
            matches!(
                &m.content,
                crate::messages::MessageContent::Blocks(blocks)
                    if blocks.iter().any(|b| matches!(b, crate::messages::ContentBlock::Text { text, .. } if text == "answer-A"))
            )
        })
        .expect("answer-A retained");
    let crate::messages::MessageContent::Blocks(a_blocks) = &a.content else {
        panic!();
    };
    assert!(
        a_blocks
            .iter()
            .all(|b| !matches!(b, crate::messages::ContentBlock::Thinking { .. })),
        "thinking-only B pulls A into the dropped prefix: {a_blocks:?}"
    );
    assert!(
        msgs.iter().all(|m| {
            !matches!(
                &m.content,
                crate::messages::MessageContent::Blocks(blocks)
                    if blocks.iter().any(|b| matches!(b, crate::messages::ContentBlock::Thinking { signature, .. } if signature == "sig-B"))
            )
        }),
        "thinking-only B does not keep its thinking"
    );
    let c = msgs
        .iter()
        .find(|m| {
            matches!(
                &m.content,
                crate::messages::MessageContent::Blocks(blocks)
                    if blocks.iter().any(|b| matches!(b, crate::messages::ContentBlock::Text { text, .. } if text == "answer-C"))
            )
        })
        .expect("answer-C retained");
    let crate::messages::MessageContent::Blocks(c_blocks) = &c.content else {
        panic!();
    };
    assert!(
        c_blocks.iter().any(|b| matches!(
            b,
            crate::messages::ContentBlock::Thinking { thinking, signature }
                if thinking == "think-C" && signature == "sig-C"
        )),
        "C is after k and keeps its signed pair: {c_blocks:?}"
    );
}

/// t2 (ruling 13): an open D2 search turn stays `A[T0, tool_use] · U · A[T1]`
/// with both signed blocks kept, even when T0 is over the cap. A last-assistant
/// exemption drops T0 (RED at f8d726aa) and opens a gap in front of T1.
#[test]
fn thinking_run_t2_open_turn_keeps_both_d2_halves() {
    let over_cap_sig = "y".repeat(450_000);
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("earlier question"),
        mk_reasoning("think-earlier", Some("sig-earlier")),
        ConversationItem::assistant("earlier answer"),
        ConversationItem::user("search the docs"),
        mk_reasoning("think-T0", Some(over_cap_sig.as_str())),
        ConversationItem::assistant_tool_calls(vec![mk_call("toolu_t0")]),
        ConversationItem::tool_result("toolu_t0", "hits"),
        mk_reasoning("think-T1", Some("sig-T1")),
        ConversationItem::assistant("found it"),
    ]);
    let messages = replay_json_messages(&req);
    let t0 = messages
        .iter()
        .position(|m| {
            m["role"] == "assistant"
                && m["content"].as_array().is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|b| b["type"] == "tool_use" && b["id"] == "toolu_t0")
                })
        })
        .expect("D2 first half");
    let t0_blocks = messages[t0]["content"].as_array().expect("T0 blocks");
    let t0_thinking = t0_blocks
        .iter()
        .find(|b| b["type"] == "thinking")
        .expect("open-turn T0 is kept even when the message is over the cap");
    assert_eq!(t0_thinking["thinking"], "think-T0");
    assert_eq!(
        t0_thinking["signature"].as_str().map(str::len),
        Some(over_cap_sig.len()),
        "T0 signature rides unchanged"
    );
    assert_eq!(t0_blocks[0]["type"], "thinking");
    assert_eq!(t0_blocks[1]["type"], "tool_use");
    assert_eq!(
        messages[t0 + 1]["role"],
        "user",
        "D2 split keeps the tool result between halves"
    );
    let between = messages[t0 + 1]["content"].as_array().expect("tool result");
    assert!(
        between
            .iter()
            .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == "toolu_t0"),
        "the halves are not rejoined: {between:?}"
    );
    assert_eq!(messages[t0 + 2]["role"], "assistant");
    let t1_blocks = messages[t0 + 2]["content"].as_array().expect("T1 blocks");
    let t1_thinking = t1_blocks
        .iter()
        .find(|b| b["type"] == "thinking")
        .expect("T1 kept");
    assert_eq!(t1_thinking["thinking"], "think-T1");
    assert_eq!(t1_thinking["signature"], "sig-T1");
    let assistants = replay_assistant_blocks(&messages);
    let earlier = thinking_run_by_text(&assistants, "earlier answer");
    assert_eq!(
        thinking_run_sig(earlier),
        Some("sig-earlier"),
        "an open-turn oversize message is not a prefix drop point: {earlier:?}"
    );
    let sigs: Vec<&str> = assistants
        .iter()
        .filter_map(|blocks| thinking_run_sig(blocks))
        .collect();
    assert_eq!(
        sigs,
        vec![
            "sig-earlier",
            t0_thinking["signature"].as_str().unwrap(),
            "sig-T1"
        ],
        "no thinking block is omitted between the kept blocks"
    );
}

/// t3 (øp 07:04 ET): a prior-turn block owned by a different Claude model is
/// forwarded unchanged. Restoring the slug mismatch strip turns this red.
#[test]
fn thinking_run_t3_claude_to_claude_thinking_forwarded() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("opus-think", Some("sig-opus")),
        ConversationItem::assistant_with_model("opus answer", "claude-opus-4-6"),
        ConversationItem::user("q2"),
        mk_reasoning("sonnet-think", Some("sig-sonnet")),
        ConversationItem::assistant_with_model("sonnet answer", "claude-sonnet-5"),
    ])
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let opus = thinking_run_by_text(&assistants, "opus answer");
    let opus_thinking = opus
        .iter()
        .find(|b| b["type"] == "thinking")
        .expect("Claude-owned thinking from another Claude model is forwarded");
    assert_eq!(opus_thinking["thinking"], "opus-think");
    assert_eq!(opus_thinking["signature"], "sig-opus");
    assert_eq!(
        thinking_run_sig(thinking_run_by_text(&assistants, "sonnet answer")),
        Some("sig-sonnet")
    );
}

/// t4 (ruling 14; re-read under t4″, øp 08:19 ET; renamed per apex r15
/// addendum 9). NOT "owner-None is forwarded": t4″ suppresses a truly
/// ownerless signed block (n3). This block is forwarded only because the
/// skip-None scan crosses the `model_id: None` assistant AND the user turn
/// to the later claude-sonnet-5 owner (the accepted n5 hole), and it sits in
/// the kept run like any other block. The None-stops owner rule (naive t4′,
/// fail-closed on None) goes red here and in n2.
#[test]
fn thinking_run_t4_skip_none_crosses_turn_to_later_owner() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q0"),
        mk_reasoning("prior-think", Some("sig-prior")),
        ConversationItem::assistant_with_model("prior answer", "claude-sonnet-5"),
        ConversationItem::user("q1"),
        mk_reasoning("orphan-think", Some("sig-none")),
        ConversationItem::assistant("orphan answer"),
        ConversationItem::user("q2"),
        mk_reasoning("current-think", Some("sig-current")),
        ConversationItem::assistant_with_model("current answer", "claude-sonnet-5"),
    ])
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let orphan = thinking_run_by_text(&assistants, "orphan answer");
    let orphan_thinking = orphan
        .iter()
        .find(|b| b["type"] == "thinking")
        .expect("skip-None crosses the None assistant and the user turn to the later claude-sonnet-5 owner, so the block is forwarded");
    assert_eq!(orphan_thinking["thinking"], "orphan-think");
    assert_eq!(orphan_thinking["signature"], "sig-none");
    let sigs: Vec<Option<&str>> = assistants
        .iter()
        .map(|blocks| thinking_run_sig(blocks))
        .collect();
    assert_eq!(
        sigs,
        vec![Some("sig-prior"), Some("sig-none"), Some("sig-current")],
        "the block resolved to the later Claude owner takes its place in the kept run: {assistants:?}"
    );
}

/// t5 (øp 07:04 ET, pin: already the f8 behavior). A `gpt-…` signed block on a
/// Claude request is not forwarded. Dropping the boundary check forwards it.
#[test]
fn thinking_run_t5_non_claude_owner_not_forwarded() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("gpt-think", Some("sig-gpt")),
        ConversationItem::assistant_with_model("gpt answer", "gpt-5.4"),
        ConversationItem::user("q2"),
        mk_reasoning("claude-think", Some("sig-claude")),
        ConversationItem::assistant_with_model("claude answer", "claude-sonnet-5"),
    ])
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let gpt = thinking_run_by_text(&assistants, "gpt answer");
    assert!(
        gpt.iter().all(|b| b["type"] != "thinking"),
        "a non-Claude owner stays suppressed on a Claude request: {gpt:?}"
    );
    assert!(
        gpt.iter()
            .any(|b| b["type"] == "text" && b["text"] == "gpt answer"),
        "the portable text stands: {gpt:?}"
    );
    assert_eq!(
        thinking_run_sig(thinking_run_by_text(&assistants, "claude answer")),
        Some("sig-claude")
    );
}

fn assistant_with_tool_call(text: &str, call_id: &str, model: &str) -> ConversationItem {
    ConversationItem::Assistant(AssistantItem {
        content: text.into(),
        tool_calls: vec![ToolCall {
            namespace: None,
            id: call_id.into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
        model_id: Some(model.into()),
        model_fingerprint: None,
        reasoning_effort: None,
    })
}

fn block_types(blocks: &[serde_json::Value]) -> Vec<&str> {
    blocks
        .iter()
        .map(|b| b["type"].as_str().unwrap_or("?"))
        .collect()
}

/// Arrival order (f1b hoist dropped, harness-lead 09:20 ET): with
/// ef9fb87d's storage order a Reasoning after an Assistant in one buffer is
/// a neutral-render T2 that arrived after the stand-ins, so it is appended in
/// item order, never hoisted. A-then-R is hand-built here.
#[test]
fn thinking_run_f1_following_sibling_keeps_arrival_order() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        assistant_with_tool_call("let me check", "call_f1", "claude-opus-9"),
        mk_reasoning("sibling-think", Some("sig-sibling")),
        ConversationItem::tool_result("call_f1", "fn main() {}"),
        ConversationItem::user("q2"),
        // t4″: the owner is forward skip-None; a Claude owner after the
        // turn keeps the block forwarded so this pins placement only.
        ConversationItem::assistant_with_model("next answer", "claude-sonnet-5"),
    ])
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let turn = thinking_run_by_text(&assistants, "let me check");
    assert_eq!(
        block_types(turn),
        vec!["text", "tool_use", "thinking"],
        "the forwarded thinking keeps arrival order: {turn:?}"
    );
    assert_eq!(turn[2]["signature"], "sig-sibling");
}

/// Arrival order (f1b hoist dropped, harness-lead 09:20 ET): with
/// ef9fb87d's storage order a Reasoning after an Assistant in one buffer is
/// a neutral-render T2 that arrived after the stand-ins, so it is appended in
/// item order, never hoisted. A-then-R is hand-built here.
/// Two following siblings keep item order after the assistant.
#[test]
fn thinking_run_f1_following_siblings_keep_item_order() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        assistant_with_tool_call("let me check", "call_f1", "claude-opus-9"),
        mk_reasoning("first-think", Some("sig-first")),
        mk_reasoning("second-think", Some("sig-second")),
        ConversationItem::tool_result("call_f1", "fn main() {}"),
        ConversationItem::user("q2"),
        // t4″: the owner is forward skip-None; a Claude owner after the
        // turn keeps the block forwarded so this pins placement only.
        ConversationItem::assistant_with_model("next answer", "claude-sonnet-5"),
    ])
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let turn = thinking_run_by_text(&assistants, "let me check");
    assert_eq!(
        block_types(turn),
        vec!["text", "tool_use", "thinking", "thinking"],
        "{turn:?}"
    );
    assert_eq!(turn[2]["signature"], "sig-first");
    assert_eq!(turn[3]["signature"], "sig-second");
}

/// f1: a Reasoning that OPENS its turn (Claude's own stream order) still
/// leads (pin: already the c1d87640 behavior), and no assistant message in
/// golden G carries a thinking block after a non-thinking block (RED at
/// c1d87640: [text, tool_use, thinking, text]).
#[test]
fn thinking_run_f1_leading_reasoning_and_golden_g_order() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("lead-think", Some("sig-lead")),
        assistant_with_tool_call("let me check", "call_f1", "claude-sonnet-5"),
        ConversationItem::tool_result("call_f1", "fn main() {}"),
        ConversationItem::user("q2"),
    ])
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let turn = thinking_run_by_text(&assistants, "let me check");
    assert_eq!(
        block_types(turn),
        vec!["thinking", "text", "tool_use"],
        "{turn:?}"
    );

    for blocks in replay_assistant_blocks(&replay_json_messages(&fixture_g())) {
        let first_other = blocks.iter().position(|b| b["type"] != "thinking");
        if let Some(i) = first_other {
            assert!(
                blocks[i..].iter().all(|b| b["type"] != "thinking"),
                "golden G: thinking after a non-thinking block: {blocks:?}"
            );
        }
    }
}

fn assistant_text(text: &str, model: &str) -> ConversationItem {
    ConversationItem::Assistant(AssistantItem {
        content: text.into(),
        tool_calls: vec![],
        model_id: Some(model.into()),
        model_fingerprint: None,
        reasoning_effort: None,
    })
}

/// Arrival order (f1b hoist dropped, harness-lead 09:20 ET): with
/// ef9fb87d's storage order a Reasoning after an Assistant in one buffer is
/// a neutral-render T2 that arrived after the stand-ins, so it is appended in
/// item order, never hoisted. A-then-R is hand-built here.
/// Consecutive assistants merge into ONE wire message; a following
/// Reasoning is appended after both, not hoisted to the message head.
#[test]
fn thinking_run_f1b_merged_assistants_keep_arrival_order() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        assistant_text("first part", "claude-opus-9"),
        assistant_with_tool_call("let me check", "call_f1b", "claude-opus-9"),
        mk_reasoning("merged-think", Some("sig-merged")),
        ConversationItem::tool_result("call_f1b", "fn main() {}"),
        ConversationItem::user("q2"),
        // t4″: the owner is forward skip-None; a Claude owner after the
        // turn keeps the block forwarded so this pins placement only.
        ConversationItem::assistant_with_model("next answer", "claude-sonnet-5"),
    ])
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let turn = thinking_run_by_text(&assistants, "let me check");
    assert_eq!(
        block_types(turn),
        vec!["text", "text", "tool_use", "thinking"],
        "the forwarded thinking keeps arrival order in the merged message: {turn:?}"
    );
    assert_eq!(turn[0]["text"], "first part");
    assert_eq!(turn[1]["text"], "let me check");
    assert_eq!(turn[3]["signature"], "sig-merged");
}

// ----------------------------------------------------------------------------
// t4″ (øp 08:19 ET: "adopt t4″: shared skip-None owner helper, drop
// non-Claude and ownerless signed blocks"; apex r15 addenda 3 and 5) and the
// #8 slug blocker (apex addendum 5).
// ----------------------------------------------------------------------------

fn body_sigs(req: &ConversationRequest) -> Vec<String> {
    replay_json_messages(req)
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .filter(|b| b["type"] == "thinking")
        .filter_map(|b| b["signature"].as_str().map(str::to_owned))
        .collect()
}

fn t4pp_search_tools() -> Vec<ToolSpec> {
    ["search_tool", "tool_search_tool_regex", "lookup", "read_account"]
        .into_iter()
        .map(|name| ToolSpec {
            namespace: None,
            name: name.into(),
            description: Some(format!("{name} description")),
            parameters: serde_json::json!({"type": "object", "properties": {"query": {"type": "string"}}}),
            exposure: crate::ToolExposure::default(),
        })
        .collect()
}

fn t4pp_server_call() -> ConversationItem {
    ConversationItem::Discovery {
        item: super::tool_search::ToolSearchItem::from_wire(serde_json::json!({
            "type": "server_tool_use", "id": "srvtoolu_t4", "name": "tool_search_tool_regex",
            "input": {"query": "lookup account"}
        }))
        .unwrap(),
    }
}

fn t4pp_server_result() -> ConversationItem {
    ConversationItem::Discovery {
        item: super::tool_search::ToolSearchItem::from_wire(serde_json::json!({
            "type": "tool_search_tool_result", "tool_use_id": "srvtoolu_t4",
            "content": {"type": "tool_search_tool_search_result", "tool_references": [
                {"type": "tool_reference", "tool_name": "lookup"}
            ]}
        }))
        .unwrap(),
    }
}

/// t5b (apex #8 blocker; harness-lead): a Messages row whose request model id
/// lacks "claude" keeps its OWN thinking (owner == request slug), open tool
/// loop included. At 0937e96b the non-Vertex owner was suppressed, so the
/// open loop sent [text, tool_use]. A foreign owner on the same row is still
/// suppressed.
#[test]
fn thinking_run_t5b_own_slug_thinking_never_suppressed() {
    let alias = "sonnet-5-5";
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("gpt-think", Some("sig-gpt")),
        ConversationItem::assistant_with_model("gpt answer", "gpt-5.4"),
        ConversationItem::user("q2"),
        mk_reasoning("own-think", Some("sig-own")),
        assistant_with_tool_call("own answer", "call_t5b", alias),
        ConversationItem::tool_result("call_t5b", "fn main() {}"),
    ])
    .with_model(alias);
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let own = thinking_run_by_text(&assistants, "own answer");
    assert_eq!(
        block_types(own),
        vec!["thinking", "text", "tool_use"],
        "own-slug thinking rides in the open tool loop: {own:?}"
    );
    assert_eq!(own[0]["signature"], "sig-own");
    let gpt = thinking_run_by_text(&assistants, "gpt answer");
    assert!(
        gpt.iter().all(|b| b["type"] != "thinking"),
        "a foreign owner on a non-claude-named row stays suppressed: {gpt:?}"
    );
}

/// n1 (apex r15 addendum 3; RED at f8d726aa and at 0937e96b): gpt-owned
/// signed reasoning behind a neutral `Assistant(None)` render resolves (skip
/// None) to its gpt owner and is NOT forwarded to a Claude request.
#[test]
fn thinking_run_n1_neutral_none_does_not_hide_a_gpt_owner() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("g1-think", Some("sig-g1")),
        ConversationItem::assistant("[neutral render]"),
        ConversationItem::assistant_with_model("gpt answer", "gpt-5.4"),
        ConversationItem::user("q2"),
        mk_reasoning("claude-think", Some("sig-claude")),
        ConversationItem::assistant_with_model("claude answer", "claude-sonnet-5"),
    ])
    .with_model("claude-sonnet-5");
    assert_eq!(body_sigs(&req), vec!["sig-claude".to_string()]);
}

/// n2 (pin; kills the naive t4′ mutant, stop-at-None + fail-closed): Claude's
/// own signed reasoning behind a neutral `Assistant(None)` resolves to its
/// real Claude owner and IS forwarded.
#[test]
fn thinking_run_n2_neutral_none_keeps_claude_thinking() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("c1-think", Some("sig-c1")),
        ConversationItem::assistant("[neutral render]"),
        ConversationItem::assistant_with_model("c1 answer", "claude-sonnet-5"),
        ConversationItem::user("q2"),
    ])
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let turn = thinking_run_by_text(&assistants, "c1 answer");
    assert_eq!(turn[0]["type"], "thinking", "{turn:?}");
    assert_eq!(turn[0]["signature"], "sig-c1");
}

/// n3 (RED at 0937e96b; mutant: forward): a trailing signed reasoning with no
/// `Some` owner after it is not forwarded on a Claude request.
#[test]
fn thinking_run_n3_trailing_ownerless_signed_not_forwarded() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("a1-think", Some("sig-a1")),
        ConversationItem::assistant_with_model("a1", "claude-sonnet-5"),
        ConversationItem::user("q2"),
        mk_reasoning("trailing-think", Some("sig-trailing")),
    ])
    .with_model("claude-sonnet-5");
    assert_eq!(body_sigs(&req), vec!["sig-a1".to_string()]);
}

/// n4 (pin, apex r15 addendum 5): EL's two q1 permutations. The ONE helper
/// resolves R forward (skip None) and projection and the encoder agree:
/// prev opus / next gpt-5 → stripped and suppressed; prev gpt-5 / next
/// sonnet-5 → kept (T0) and forwarded. At 0937e96b the two disagreed.
#[test]
fn thinking_run_n4_projection_and_encoder_share_the_owner() {
    use crate::conversation::projection::{
        Boundary, forward_owner_models, inert_route, project_switch_history,
    };
    let target = "claude-sonnet-5";
    for (prev, next, forwarded) in [("claude-opus-9", "gpt-5", false), ("gpt-5", target, true)] {
        let items = vec![
            ConversationItem::user("q1"),
            assistant_with_tool_call("prev answer", "call_n4", prev),
            mk_reasoning("n4-think", Some("sig-n4")),
            ConversationItem::tool_result("call_n4", "ok"),
            ConversationItem::user("q2"),
            assistant_text("next answer", next),
            ConversationItem::user("q3"),
        ];
        assert_eq!(
            forward_owner_models(&items)[2],
            Some(next),
            "helper verdict"
        );
        let projected = project_switch_history(
            &items,
            target,
            Boundary::Vertex,
            None,
            &inert_route(Boundary::Vertex),
        );
        let kept = projected.items.iter().any(|i| {
            matches!(i, ConversationItem::Reasoning(r)
                if r.encrypted_content.as_deref() == Some("sig-n4"))
        });
        let encoded = body_sigs(&ConversationRequest::from_items(items.clone()).with_model(target))
            .contains(&"sig-n4".to_string());
        assert_eq!(kept, forwarded, "projection, prev={prev} next={next}");
        assert_eq!(encoded, forwarded, "encoder, prev={prev} next={next}");
    }
}

/// n6 (pin, apex r15 addendum 5; the D2-flush owner leak): a neutral
/// `Assistant(None)` is buffered, the paired D2 discovery flush closes it,
/// and R2 follows. R2 resolves to its gpt owner and is suppressed; the stale
/// buffered owner (None ⇒ forwarded at 0937e96b) no longer exists.
#[test]
fn thinking_run_n6_d2_flush_does_not_leak_a_stale_owner() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        ConversationItem::assistant("[neutral render]"),
        t4pp_server_call(),
        t4pp_server_result(),
        mk_reasoning("r2-think", Some("sig-r2")),
        ConversationItem::assistant_with_model("gpt answer", "gpt-5.4"),
        ConversationItem::user("q2"),
    ])
    .with_tools(t4pp_search_tools())
    .with_model("claude-sonnet-5");
    let messages = replay_json_messages(&req);
    assert!(
        messages
            .iter()
            .any(|m| m["content"].as_array().is_some_and(|c| c
                .iter()
                .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == "srvtoolu_t4"))),
        "the D2 pair flushed: {messages:?}"
    );
    assert!(body_sigs(&req).is_empty(), "{messages:?}");
}

/// Arrival order: a discovery server_tool_use buffered with no assistant,
/// then R — the block is APPENDED after the tool_use (Claude's own
/// interleaved stream order).
#[test]
fn thinking_run_server_block_then_reasoning_appends() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        t4pp_server_call(),
        mk_reasoning("between-think", Some("sig-between")),
        t4pp_server_result(),
        ConversationItem::assistant_with_model("answer", "claude-sonnet-5"),
        ConversationItem::user("q2"),
    ])
    .with_tools(t4pp_search_tools())
    .with_model("claude-sonnet-5");
    let messages = replay_json_messages(&req);
    let call = messages
        .iter()
        .find(|m| {
            m["role"] == "assistant"
                && m["content"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|b| b["id"] == "srvtoolu_t4"))
        })
        .expect("the call-half message");
    assert_eq!(
        block_types(call["content"].as_array().unwrap()),
        vec!["tool_use", "thinking"],
        "{messages:?}"
    );
}

/// Arrival order with a server block (f1b hoist dropped; ant @01a3657:
/// thinking after server_tool_use is legal): [server_tool_use, A, R] keeps
/// item order, so the thinking never jumps the server block.
#[test]
fn thinking_run_server_block_then_assistant_then_reasoning_keeps_arrival_order() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        t4pp_server_call(),
        ConversationItem::assistant_with_model("answer", "claude-sonnet-5"),
        mk_reasoning("after-think", Some("sig-after")),
        t4pp_server_result(),
        ConversationItem::assistant_with_model("done", "claude-sonnet-5"),
        ConversationItem::user("q2"),
    ])
    .with_tools(t4pp_search_tools())
    .with_model("claude-sonnet-5");
    let assistants = replay_assistant_blocks(&replay_json_messages(&req));
    let turn = thinking_run_by_text(&assistants, "answer");
    assert_eq!(
        block_types(turn),
        vec!["tool_use", "text", "thinking"],
        "{turn:?}"
    );
    assert_eq!(turn[2]["signature"], "sig-after");
}

// ----------------------------------------------------------------------------
// apex #8 re-review @f6ac9658 (harness-lab@601d85c HANDOFF-apex-harness.md,
// r15 addendum 9): p-A, p-B, t5c. Lifted from apex's scratch tests
// (apex_a_*, apex_b_*, apex_m1_*), adapted.
// ----------------------------------------------------------------------------

fn last_assistant_shape(req: &ConversationRequest) -> Vec<String> {
    let assistants = replay_assistant_blocks(&replay_json_messages(req));
    let last = assistants.last().expect("an assistant message");
    last.iter()
        .map(|b| match b["type"].as_str().unwrap_or("?") {
            "thinking" => format!("thinking:{}", b["signature"].as_str().unwrap_or("")),
            "text" => format!("text:{}", b["text"].as_str().unwrap_or("")),
            t => t.to_string(),
        })
        .collect()
}

/// p-A (apex r15 addendum 9): the neutral render of a Claude-origin turn
/// under ef9fb87d's block-close storage, [R1, A(None), A(None), R2,
/// A(claude, tool_use)], replays in ARRIVAL order: T2 stays after both
/// stand-ins. The 2124b104 hoist sent [T1, T2, stand-in, stand-in,
/// tool_use], thinking moved ahead of the search blocks (ant lab#47/#48).
#[test]
fn thinking_run_pa_neutral_render_keeps_arrival_order() {
    let slug = "claude-opus-5-5";
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("t1", Some("sig-t1")),
        ConversationItem::assistant("[stand-in call]"),
        ConversationItem::assistant("[stand-in result]"),
        mk_reasoning("t2", Some("sig-t2")),
        assistant_with_tool_call("", "call_a", slug),
        ConversationItem::tool_result("call_a", "ok"),
    ])
    .with_model(slug);
    assert_eq!(
        last_assistant_shape(&req),
        vec![
            "thinking:sig-t1",
            "text:[stand-in call]",
            "text:[stand-in result]",
            "thinking:sig-t2",
            "tool_use"
        ],
        "provider-relative (arrival) order"
    );
}

fn pb_web_search_btc() -> ConversationItem {
    ConversationItem::BackendToolCall(BackendToolCallItem {
        kind: BackendToolKind::WebSearch(rs::WebSearchToolCall {
            id: "ws_pb".to_string(),
            status: rs::WebSearchCallStatus::Completed,
            action: Some(rs::WebSearchToolCallAction::Search(
                rs::WebSearchActionSearch {
                    query: Some("pb".to_string()),
                    queries: None,
                    sources: Some(vec![]),
                },
            )),
        }),
    })
}

fn pb_items(owner: &str) -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("q1"),
        mk_reasoning("r1", Some("sig-r1")),
        pb_web_search_btc(),
        ConversationItem::assistant("[stand-in call]"),
        ConversationItem::assistant("[stand-in result]"),
        mk_reasoning("r2", Some("sig-r2")),
        ConversationItem::assistant_with_model("answer", owner),
        ConversationItem::user("q2"),
    ]
}

/// p-B (apex r15 addendum 9, optional pin): a Responses-origin neutral render
/// keeps a same-response web_search BackendToolCall in place,
/// [R1, ws, A(None), A(None), R2, A(owner)]. Wherever R2 is kept it lands
/// after both stand-ins, with no panic (2124b104's debug_assert fired on all
/// three). On a Claude row with a gpt owner, R2 is suppressed before
/// placement.
#[test]
fn thinking_run_pb_responses_neutral_render_keeps_arrival_order() {
    let r2_after_stand_ins = |req: &ConversationRequest| {
        let msgs = replay_assistant_blocks(&replay_json_messages(req));
        let blocks: Vec<&serde_json::Value> = msgs.iter().flatten().collect();
        let pos = |pred: &dyn Fn(&serde_json::Value) -> bool| blocks.iter().position(|b| pred(b));
        let r2 = pos(&|b| b["signature"] == "sig-r2").expect("R2 kept");
        let stand_in = pos(&|b| b["text"] == "[stand-in result]").expect("stand-in");
        assert!(r2 > stand_in, "R2 after both stand-ins: {msgs:?}");
    };
    for (owner, slug) in [
        ("gpt-5.5", Some("gpt-5.5")),
        ("claude-sonnet-5-5", Some("claude-opus-5-5")),
        ("gpt-5.5", None),
    ] {
        let mut req = ConversationRequest::from_items(pb_items(owner));
        req.model = slug.map(str::to_owned);
        r2_after_stand_ins(&req);
    }
    let suppressed =
        ConversationRequest::from_items(pb_items("gpt-5.5")).with_model("claude-opus-5-5");
    assert!(body_sigs(&suppressed).is_empty());
}

/// t5c (apex r15 addendum 9; kills mutant `slug_is_claude := true`): on a
/// non-"claude"-named Messages row (sonnet-5-5), a DIFFERENT Claude model's
/// signed thinking is suppressed: the "both Claude" carve-out needs the slug
/// itself to classify as Claude.
#[test]
fn thinking_run_t5c_alias_row_suppresses_foreign_claude_owner() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        mk_reasoning("opus-think", Some("sig-opus")),
        ConversationItem::assistant_with_model("opus answer", "claude-opus-5-5"),
        ConversationItem::user("q2"),
    ])
    .with_model("sonnet-5-5");
    assert!(body_sigs(&req).is_empty());
}

// ============================================================================
// (c) Trailing-assistant repair — S-014
// ============================================================================

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: trailing_plain_text_assistant_gets_continue_sentinel (adapted)
#[test]
fn trailing_plain_text_assistant_gets_continue_sentinel() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("hello"),
        ConversationItem::assistant("hi there"),
    ])
    .with_model("messages-compatible-model");
    let msgs = build_messages_request(&req);
    assert_eq!(
        msgs.messages().len(),
        3,
        "user + assistant + synthetic user: {msgs:?}"
    );
    let last = msgs.messages().last().unwrap();
    assert!(
        matches!(last.role, crate::messages::MessageRole::User),
        "the appended sentinel must be a user message"
    );
    assert_eq!(
        sentinel_text(last),
        "[Continue]",
        "plain-text assistant ending gets the [Continue] sentinel"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: trailing_tool_use_assistant_gets_awaiting_sentinel (re-derived)
/// Re-derived at the repair-fn level: through the full pipeline a trailing
/// assistant can never retain a tool_use — the adjacency stage strips it
/// first, exactly as in the port source, whose own test therefore only
/// asserts the negative side. The awaiting branch is exercised directly here
/// as defensive parity, with the negative arm at the same level.
#[test]
fn trailing_tool_use_assistant_gets_awaiting_sentinel() {
    let mut msgs = vec![m_assistant(vec![m_text("working"), m_tool_use("tc1")])];
    repair_trailing_assistant(&mut msgs);
    assert_eq!(msgs.len(), 2, "a synthetic user sentinel is appended");
    let last = &msgs[1];
    assert!(matches!(last.role, crate::messages::MessageRole::User));
    assert_eq!(
        sentinel_text(last),
        "[Awaiting tool result]",
        "a trailing assistant with a tool_use gets the awaiting sentinel"
    );

    let mut plain = vec![m_assistant(vec![m_text("done")])];
    repair_trailing_assistant(&mut plain);
    assert_eq!(
        sentinel_text(&plain[1]),
        "[Continue]",
        "a tool_use-free trailing assistant gets [Continue]"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: forked_conversation_ending_with_assistant_gets_sentinel (adapted)
#[test]
fn forked_conversation_ending_with_assistant_gets_sentinel() {
    // A fork/resume snapshot that ends on an assistant boundary.
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("analyze this code"),
        ConversationItem::assistant("I'll analyze the code for you."),
    ])
    .with_model("messages-compatible-model");
    let msgs = build_messages_request(&req);
    assert_eq!(
        msgs.messages().len(),
        3,
        "forked assistant-ending conv needs a sentinel: {msgs:?}"
    );
    let last = msgs.messages().last().unwrap();
    assert!(matches!(last.role, crate::messages::MessageRole::User));
    assert_eq!(sentinel_text(last), "[Continue]");
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: history_cache_control_lands_on_synthetic_user_after_trailing_assistant (adapted)
#[test]
fn history_cache_control_lands_on_synthetic_user_after_trailing_assistant() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("hi"),
        ConversationItem::assistant("response"),
    ])
    .with_model("messages-compatible-model");
    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let last = &json["messages"][2];
    assert_eq!(last["role"], "user");
    assert_eq!(
        last["content"][0]["cache_control"]["type"], "ephemeral",
        "the synthetic trailing user message must carry the cache breakpoint: {json:#}"
    );
    for block in json["messages"][1]["content"].as_array().unwrap() {
        assert!(
            block.get("cache_control").is_none(),
            "the assistant turn must not carry the marker: {json:#}"
        );
    }
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: no_synthetic_user_when_ending_on_user (re-derived)
/// Negation arm of the repair rule: a history ending on a user message gets
/// no synthetic append.
#[test]
fn no_synthetic_user_when_ending_on_user() {
    let req = ConversationRequest::from_items(vec![ConversationItem::user("hello")])
        .with_model("messages-compatible-model");
    let msgs = build_messages_request(&req);
    assert_eq!(msgs.messages().len(), 1, "no synthetic message needed");
    assert!(matches!(
        msgs.messages()[0].role,
        crate::messages::MessageRole::User
    ));
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: no_synthetic_user_after_tool_result (re-derived)
/// Negation arm of the repair rule: a paired tool result ends the history on
/// a user message, so the last message must be the real tool_result, not a
/// synthetic sentinel.
#[test]
fn no_synthetic_user_after_tool_result() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("run ls"),
        ConversationItem::assistant_tool_calls(vec![mk_call("toolu_pair")]),
        ConversationItem::tool_result("toolu_pair", "file.txt"),
    ])
    .with_model("messages-compatible-model");
    let msgs = build_messages_request(&req);
    let last = msgs.messages().last().unwrap();
    assert!(
        matches!(last.role, crate::messages::MessageRole::User),
        "tool_result is role:user — no synthetic needed"
    );
    assert!(
        matches!(
            blocks_of(last).first(),
            Some(crate::messages::ContentBlock::ToolResult { .. })
        ),
        "the last message must be the real tool_result, not a sentinel: {last:?}"
    );
}

// ============================================================================
// (e) tool_result hoist — S-022
// ============================================================================

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s022_hoists_tool_result_when_preceded_by_text (adapted)
#[test]
fn s022_hoists_tool_result_when_preceded_by_text() {
    let mut msgs = vec![m_user(vec![
        m_text("Warning: too many processes"),
        m_tool_result("tc1"),
    ])];
    hoist_tool_results_to_front(&mut msgs);
    let blocks = blocks_of(&msgs[0]);
    let crate::messages::ContentBlock::ToolResult { tool_use_id, .. } = &blocks[0] else {
        panic!("the tool_result must be hoisted to the front: {blocks:?}");
    };
    assert_eq!(tool_use_id, "tc1");
    assert!(
        matches!(&blocks[1], crate::messages::ContentBlock::Text { text, .. }
            if text == "Warning: too many processes"),
        "the text block follows: {blocks:?}"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s022_stable_partition_preserves_relative_order (adapted)
#[test]
fn s022_stable_partition_preserves_relative_order() {
    let mut msgs = vec![m_user(vec![
        m_tool_result("tcA"),
        m_text("mid"),
        m_tool_result("tcB"),
        m_text("end"),
    ])];
    hoist_tool_results_to_front(&mut msgs);
    let blocks = blocks_of(&msgs[0]);
    assert_eq!(blocks.len(), 4);
    let crate::messages::ContentBlock::ToolResult { tool_use_id: a, .. } = &blocks[0] else {
        panic!("{blocks:?}");
    };
    let crate::messages::ContentBlock::ToolResult { tool_use_id: b, .. } = &blocks[1] else {
        panic!("{blocks:?}");
    };
    assert_eq!(
        (a.as_str(), b.as_str()),
        ("tcA", "tcB"),
        "relative order of results is preserved"
    );
    assert!(
        matches!(&blocks[2], crate::messages::ContentBlock::Text { text, .. } if text == "mid")
            && matches!(&blocks[3], crate::messages::ContentBlock::Text { text, .. } if text == "end"),
        "the text blocks follow in relative order: {blocks:?}"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s022_noop_when_tool_results_already_leading (adapted)
#[test]
fn s022_noop_when_tool_results_already_leading() {
    let mut msgs = vec![m_user(vec![m_tool_result("tc1"), m_text("trailing")])];
    hoist_tool_results_to_front(&mut msgs);
    let blocks = blocks_of(&msgs[0]);
    assert_eq!(blocks.len(), 2);
    assert!(
        matches!(&blocks[0], crate::messages::ContentBlock::ToolResult { tool_use_id, .. }
            if tool_use_id == "tc1")
            && matches!(&blocks[1], crate::messages::ContentBlock::Text { text, .. }
                if text == "trailing"),
        "already-correct ordering is a no-op: {blocks:?}"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s022_noop_when_no_tool_results (adapted)
#[test]
fn s022_noop_when_no_tool_results() {
    let mut msgs = vec![m_user(vec![m_text("hello"), m_text("world")])];
    hoist_tool_results_to_front(&mut msgs);
    let blocks = blocks_of(&msgs[0]);
    assert!(
        matches!(&blocks[0], crate::messages::ContentBlock::Text { text, .. } if text == "hello")
            && matches!(&blocks[1], crate::messages::ContentBlock::Text { text, .. } if text == "world"),
        "a message with no tool_result is untouched: {blocks:?}"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s022_does_not_touch_assistant_messages (adapted)
#[test]
fn s022_does_not_touch_assistant_messages() {
    let mut msgs = vec![m_assistant(vec![m_text("thinking"), m_tool_use("tc1")])];
    hoist_tool_results_to_front(&mut msgs);
    let blocks = blocks_of(&msgs[0]);
    assert!(
        matches!(&blocks[0], crate::messages::ContentBlock::Text { text, .. } if text == "thinking")
            && matches!(&blocks[1], crate::messages::ContentBlock::ToolUse { id, .. } if id == "tc1"),
        "assistant messages are not reordered: {blocks:?}"
    );
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: s022_e2e_warning_injected_between_tool_use_and_result (re-derived)
/// Re-derived for grok, post-MW-2 (MW-2 R1 ripple, disclosed in the MW-2 R1
/// commit): the same-role merge now puts the out-of-band warning and its
/// tool_result into ONE user message directly following the assistant
/// tool_use, so the pair is message-adjacent and SURVIVES (pre-MW-2 the
/// warning sat in its own message, split the pair, and the message-level
/// S-021 strip removed both sides). This is exactly the S-022 shape the
/// tool_result hoist was written for — the hoist is LIVE in this scenario
/// and reorders the merged message to [tool_result, warning text]. The
/// load-bearing wire invariant (a tool_result-bearing message leads with
/// its tool_result) is what this test pins.
#[test]
fn s022_e2e_warning_injected_between_tool_use_and_result() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("do the thing"),
        ConversationItem::assistant_tool_calls(vec![mk_call("tc1")]),
        // Out-of-band warning injected into history between the tool call
        // and its output.
        ConversationItem::user("Warning: too many processes"),
        ConversationItem::tool_result("tc1", "ok"),
    ])
    .with_model("messages-compatible-model");
    let msgs = build_messages_request(&req);
    // MW-2 R1 ripple (disclosed in the MW-2 R1 commit): the warning and its
    // tool_result are consecutive user-role items, so the same-role merge
    // puts them in ONE user message directly following the assistant. The
    // pair is message-adjacent and SURVIVES (pre-MW-2 the warning sat in
    // its own message, split the pair, and the message-level strip removed
    // both sides) — this is exactly the S-022 shape the hoist was written
    // for.
    assert_eq!(msgs.messages().len(), 3, "{:?}", msgs.messages());
    assert!(
        blocks_of(&msgs.messages()[1])
            .iter()
            .any(|b| matches!(b, crate::messages::ContentBlock::ToolUse { .. })),
        "the now-adjacent tool_use must survive: {:?}",
        msgs.messages()
    );
    // The load-bearing wire invariant (S-022) is unchanged: any
    // tool_result-bearing message must lead with its tool_result — the
    // hoist puts the result ahead of the warning text inside the merged
    // message.
    for (i, msg) in msgs.messages().iter().enumerate() {
        let blocks = blocks_of(msg);
        if blocks
            .iter()
            .any(|b| matches!(b, crate::messages::ContentBlock::ToolResult { .. }))
        {
            assert!(
                matches!(
                    blocks.first(),
                    Some(crate::messages::ContentBlock::ToolResult { .. })
                ),
                "messages[{i}]: a tool_result-bearing message must lead with it"
            );
        }
    }
    let merged = &msgs.messages()[2];
    assert!(
        blocks_of(merged)
            .first()
            .is_some_and(|b| { matches!(b, crate::messages::ContentBlock::ToolResult { .. }) })
            && blocks_of(merged).iter().any(|b| matches!(
                b,
                crate::messages::ContentBlock::Text {
                    text, ..
                } if text == "Warning: too many processes"
            )),
        "the merged user message is [tool_result, warning text]: {merged:?}"
    );
    assert_adjacency_invariant(msgs.messages());
}

// ============================================================================
// (d) Per-model helpers — combination arms through the full builder
// ============================================================================

/// New grok-shape test (MW-1 spec D4, re-adjudicated ledger 2026-09-12): an
/// explicit request budget wins over the per-model cap and is floored at 1
/// (never serialized below the floor); a no-budget request falls back to
/// the R5 pin-sourced table row (MW-3, disclosed amendment below), else 0 —
/// the live proxy tolerates 0 (pre-MW-1 wire parity; a floor-1 fallback
/// guaranteed truncation, L2 l2_messages_wire).
#[test]
fn d4_max_tokens_combination_arms() {
    fn built_max(model: &str, max_output_tokens: Option<u32>) -> u32 {
        let req = ConversationRequest {
            items: vec![ConversationItem::user("hi")],
            model: Some(model.to_string()),
            reasoning_effort: None,
            max_output_tokens,
            ..Default::default()
        };
        build_messages_request(&req).max_tokens()
    }
    assert_eq!(
        built_max("claude-sonnet-5", Some(4096)),
        4096,
        "set + known slug: the request value wins"
    );
    assert_eq!(
        built_max("some-unknown-slug", Some(4096)),
        4096,
        "set + unknown slug: the request value wins"
    );
    assert_eq!(
        built_max("claude-sonnet-5", Some(0)),
        crate::messages_model::MESSAGES_MAX_OUTPUT_TOKENS_FLOOR,
        "explicit budget is floored: Some(0) never serializes 0"
    );
    // MW-3 R5 (disclosed amendment of the MW-1 empty-table arm): an
    // endpoint-agreement slug now falls back to its pinned row.
    assert_eq!(
        built_max("claude-sonnet-5", None),
        128_000,
        "unset + agreement slug: the pin-sourced table row wins"
    );
    // R5: a DIVERGENT slug is withheld (no row) and takes the 0 fallback;
    // so does an unknown slug — the pre-MW-3 wire parity for both.
    // ANTHROPIC-WIRE-1 (cut 5, disclosed amendment of the MW-3 arm): the
    // dotted 4.6–4.8 spellings now alias to their adopted rows (128000 —
    // see r5_divergent_slugs_alias_resolution); this arm keeps a divergent
    // slug with no row in EITHER spelling.
    assert_eq!(
        built_max("claude-opus-4.5", None),
        0,
        "unset + no-row-in-either-spelling divergent slug: proxy-tolerated 0"
    );
    assert_eq!(
        built_max("some-unknown-slug", None),
        0,
        "unset + unknown slug: proxy-tolerated 0, pre-MW-1 wire parity"
    );
}

// ============================================================================
// Regression pin (spec §3): System → system-param placement
// ============================================================================

/// Regression pin (spec §3, grok-shape — grok already places system items
/// correctly, this exists so a future change cannot silently move them into
/// `messages`): `ConversationItem::System` lands in the request's `system`
/// param and contributes no message of its own.
#[test]
fn regression_pin_system_items_land_in_system_param_not_messages() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::user("Fix the bug"),
    ])
    .with_model("messages-compatible-model");
    let json = serde_json::to_value(build_messages_request(&req)).unwrap();

    let system = json["system"]
        .as_array()
        .expect("system param present: {json:#}");
    assert!(
        system
            .iter()
            .any(|b| b["text"] == "You are a helpful assistant."),
        "the system text must be in the system param: {json:#}"
    );

    let messages = json["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        1,
        "the system item must not contribute a message: {json:#}"
    );
    assert_eq!(messages[0]["role"], "user");
    for block in messages[0]["content"].as_array().unwrap() {
        assert_ne!(
            block["text"], "You are a helpful assistant.",
            "system text must never appear inside messages: {json:#}"
        );
    }
}
// ============================================================================
// (f) R1 — same-role merge (MW-2)
// ============================================================================

/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/bedrock.rs :: request_merges_consecutive_tool_results (re-expressed; Bedrock wire evidence — assertion tightened for the xli merge rule + Vertex/proxy class, per MW-2 spec R1/gap 8)
/// The source pins TR-item merge only: its builder still emits the user text
/// as a second user message (Converse tolerates consecutive users; it asserts
/// 2 messages / 2 blocks). This re-expression asserts the full merge:
/// `[tool_result, tool_result, user_text]` → ONE user message, 3 blocks,
/// pre-hoist order preserved. grok additionally needs the paired assistant
/// tool calls — item-level orphan cleanup (MW-1 stage 1) drops unpaired
/// results, which the source wire does not have.
#[test]
fn request_merges_consecutive_tool_results() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::system("sys"),
        assistant_with_calls(&[("tool_use_1", "read_file"), ("tool_use_2", "read_file")]),
        ConversationItem::tool_result("tool_use_1", "a"),
        ConversationItem::tool_result("tool_use_2", "b"),
        ConversationItem::user("hi"),
    ])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    assert_eq!(json["system"].as_array().unwrap().len(), 1, "{json:#}");

    let messages = json["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        3,
        "leading sentinel (D2) + one assistant + ONE merged user message: {json:#}"
    );
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["text"], "[Continue]");
    assert_eq!(messages[1]["role"], "assistant");

    let blocks = messages[2]["content"].as_array().unwrap();
    assert_eq!(
        blocks.len(),
        3,
        "merged user message: [tool_result, tool_result, text]: {json:#}"
    );
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["tool_use_id"], "tool_use_1");
    assert_eq!(blocks[1]["type"], "tool_result");
    assert_eq!(blocks[1]["tool_use_id"], "tool_use_2");
    assert_eq!(blocks[2]["type"], "text");
    assert_eq!(blocks[2]["text"], "hi");
}

/// Fresh-written: MW-2 spec D2 (gap 10) double-sentinel pin. A history whose
/// only content is a single assistant item begins AND ends on assistant, so
/// BOTH sentinels fire: the leading `[Continue]` (D2 — unconditional, since a
/// head has no result pending) and the trailing `[Continue]` (S-014, no
/// tool_use at the tail). The cache window tip lands on the trailing sentinel.
#[test]
fn leading_assistant_only_history_gets_double_sentinel() {
    let req =
        ConversationRequest::from_items(vec![ConversationItem::assistant("lone assistant reply")])
            .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let messages = json["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        3,
        "[U(\"[Continue]\"), A, U(\"[Continue]\")]: {json:#}"
    );
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["text"], "[Continue]");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["text"], "lone assistant reply");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["text"], "[Continue]");
    assert_eq!(
        marker_on_last_block(&messages[2]),
        Some("ephemeral"),
        "the cache window tip lands on the trailing sentinel: {json:#}"
    );
}

/// Fresh-written: D2's sentinel is unconditional `[Continue]` — even when the
/// leading assistant carries a `tool_use` whose result follows in history
/// (S-014's `[Awaiting tool result]` would misdescribe a head where the
/// result is already in the transcript).
#[test]
fn leading_assistant_with_tool_use_gets_continue_not_awaiting() {
    let req = ConversationRequest::from_items(vec![
        assistant_with_calls(&[("dx_1", "read_file")]),
        ConversationItem::tool_result("dx_1", "ok"),
    ])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let messages = json["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "{json:#}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"][0]["text"], "[Continue]",
        "the leading sentinel is unconditional: {json:#}"
    );
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[2]["role"], "user");
}

/// Fresh-written: R1 edge (spec gap 9b) — `System` items flush the pending
/// user run without producing a message, so user content on either side of a
/// system item stays in separate user messages.
#[test]
fn r1_system_item_flushes_pending_user_run() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::user("before the system change"),
        ConversationItem::system("new instructions"),
        ConversationItem::user("after the system change"),
    ])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let messages = json["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        2,
        "the system boundary must not merge the two user runs: {json:#}"
    );
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"][0]["text"],
        "before the system change"
    );
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"][0]["text"], "after the system change");
}

/// Fresh-written: R1 edge (spec gap 9i) — a user message left with EMPTY
/// content by the post-translation adjacency cleanup is removed (mirrors the
/// assistant half of MW-1 rule 2c); the pin's MessageParam.content is
/// non-empty (messages.ts:1207-1210), so `"content": []` must never serialize.
#[test]
fn r1_emptied_user_message_removed_after_adjacency_strip() {
    // A1's only call (pd_1) is non-adjacent — split by the user text, the
    // second assistant turn, and a system boundary — so the message-level
    // strip removes the call; the tool-result-only user message TR(pd_1)
    // sat in is then emptied by the same strip and removed.
    let req = ConversationRequest::from_items(vec![
        assistant_with_calls(&[("pd_1", "t")]),
        ConversationItem::user("in between"),
        assistant_with_calls(&[("pd_2", "t")]),
        ConversationItem::tool_result("pd_2", "late"),
        ConversationItem::system("system boundary"),
        ConversationItem::tool_result("pd_1", "early"),
    ])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let messages = json["messages"].as_array().unwrap();
    for (i, msg) in messages.iter().enumerate() {
        assert!(
            !msg["content"].as_array().is_some_and(Vec::is_empty),
            "messages[{i}] serialized with empty content: {json:#}"
        );
    }
    // The surviving shape: the non-adjacent pair is gone on both sides (no
    // pd_1 anywhere), the emptied user message is removed, and the adjacent
    // pd_2 pair survives.
    assert_eq!(messages.len(), 3, "{json:#}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["text"], "in between");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "pd_2");
}

/// Fresh-written: MW-2 spec D6 alternation PROPERTY test. For the six focus
/// sequences (a)-(f) — including the D2 double-sentinel `[A]` case — the
/// post-build message list never contains two consecutive same-role messages.
///
/// apex-ayl.89 (C3c carve-out, fix-pass 1 m7): the property holds for
/// CM-free runs — the six shapes above, none of which carries a
/// CompactionMeta item. CM-containing runs are carved out BY DESIGN: the
/// compaction metadata pieces (CompactionMeta | real | CompactionMeta |
/// SystemReminder) project as consecutive user messages, each sub-cap
/// (I2); the local invariant gate (request_builder.rs) does not reject
/// consecutive users, and Anthropic merges same-role messages
/// server-side (wire-safe). The over-cap residual of a same-class merge
/// is C1-lite's job — the shell's validate-before-install compaction
/// guard (Sites A/B) rejects it loudly instead of installing a brick.
#[test]
fn post_build_messages_never_contain_consecutive_same_role() {
    fn assert_alternates(messages: &[crate::messages::Message], label: &str) {
        for (i, (a, b)) in messages.iter().zip(messages.iter().skip(1)).enumerate() {
            assert_ne!(
                a.role, b.role,
                "{label}: consecutive same-role messages at {i}: {messages:?}"
            );
        }
    }

    // (a) [A(tool_use), TR, U(text)]
    let a = build_messages_request(
        &ConversationRequest::from_items(vec![
            assistant_with_calls(&[("pa_1", "read_file")]),
            ConversationItem::tool_result("pa_1", "ok"),
            ConversationItem::user("after the result"),
        ])
        .with_model("claude-sonnet-5"),
    );
    assert_alternates(a.messages(), "(a)");

    // (b) [U(text), A(tool_use x2), TR, TR]
    let b = build_messages_request(
        &ConversationRequest::from_items(vec![
            ConversationItem::user("before"),
            assistant_with_calls(&[("pb_1", "t"), ("pb_2", "t")]),
            ConversationItem::tool_result("pb_1", "r1"),
            ConversationItem::tool_result("pb_2", "r2"),
        ])
        .with_model("claude-sonnet-5"),
    );
    assert_alternates(b.messages(), "(b)");

    // (c) [A(text), A(tool_use)] — the orphaned call is cleaned pre-translation
    let c = build_messages_request(
        &ConversationRequest::from_items(vec![
            ConversationItem::assistant("first assistant"),
            assistant_with_calls(&[("pc_1", "t")]),
        ])
        .with_model("claude-sonnet-5"),
    );
    assert_alternates(c.messages(), "(c)");

    // (d) [TR, U, A, TR]
    let d = build_messages_request(
        &ConversationRequest::from_items(vec![
            ConversationItem::tool_result("pd_1", "early result"),
            ConversationItem::user("mid"),
            assistant_with_calls(&[("pd_1", "t"), ("pd_2", "t")]),
            ConversationItem::tool_result("pd_2", "late result"),
        ])
        .with_model("claude-sonnet-5"),
    );
    assert_alternates(d.messages(), "(d)");

    // (e) system-only prefix
    let e = build_messages_request(
        &ConversationRequest::from_items(vec![
            ConversationItem::system("one"),
            ConversationItem::system("two"),
            ConversationItem::user("after systems"),
        ])
        .with_model("claude-sonnet-5"),
    );
    assert_alternates(e.messages(), "(e)");

    // (f) the D2 double-sentinel [A] case
    let f = build_messages_request(
        &ConversationRequest::from_items(vec![ConversationItem::assistant("lone assistant")])
            .with_model("claude-sonnet-5"),
    );
    assert_alternates(f.messages(), "(f)");
}

// ============================================================================
// (g) R2 — tool-argument strictness; R3 — unified image-source parse (MW-2)
// ============================================================================

/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs :: request_rejects_non_data_images_and_non_object_tool_arguments (re-expressed; Pi wire evidence — softened from reject to degrade, per R2/R3)
/// The source hard-rejects (Err(InvalidConfiguration)) non-data images and
/// non-object tool arguments. grok's messages builder degrades instead: an
/// out-of-union / malformed image reference becomes a labeled text fallback
/// (R3) and parseable non-object arguments coerce to `{}` (R2).
#[test]
fn request_rejects_non_data_images_and_non_object_tool_arguments() {
    let req = ConversationRequest::from_items(vec![
        ConversationItem::User(UserItem {
            content: vec![
                ContentPart::Text {
                    text: "look at this".into(),
                },
                ContentPart::Image {
                    url: "not-a-data-uri".into(),
                },
            ],
            ..Default::default()
        }),
        ConversationItem::Assistant(AssistantItem {
            content: String::new().into(),
            tool_calls: vec![ToolCall {
                namespace: None,
                id: "rg_1".into(),
                name: "t".into(),
                arguments: "[]".into(),
            }],
            model_id: None,
            model_fingerprint: None,
            reasoning_effort: None,
        }),
        ConversationItem::tool_result("rg_1", "done"),
    ])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let messages = json["messages"].as_array().unwrap();

    // (R3) the unknown-scheme image degrades to the labeled text fallback,
    // never an image source.
    let user_blocks = messages[0]["content"].as_array().unwrap();
    assert_eq!(user_blocks[1]["type"], "text", "{json:#}");
    assert_eq!(user_blocks[1]["text"], "[invalid image: not-a-data-uri]");

    // (R2) parseable non-object arguments coerce to an empty object.
    let assistant_blocks = messages[1]["content"].as_array().unwrap();
    let tool_use = assistant_blocks
        .iter()
        .find(|b| b["type"] == "tool_use")
        .expect("tool_use block present: {json:#}");
    assert_eq!(tool_use["input"], serde_json::json!({}));
}

/// Fresh-written: R2 hardening — parseable NON-object arguments coerce to
/// `{}` (grok's own tool calls are always object-shaped; a non-object replayed
/// argument is a local artifact, and `{}` is the safe form). The pinned
/// contract types `ToolUseBlockParam.input` as `unknown`
/// (wirejig/refs/anthropic@d3d5028 messages.ts:2355) — this cites the pin for
/// the `unknown` typing, NOT for any object requirement; the coercion is
/// hardening beyond the pin and beyond xli (which guards only the unparseable
/// case, wire.rs:173/211).
#[test]
fn tool_arguments_parseable_non_object_coerced_to_empty_object() {
    fn tool_use_input(arguments: &str) -> serde_json::Value {
        let req = ConversationRequest::from_items(vec![
            ConversationItem::Assistant(AssistantItem {
                content: String::new().into(),
                tool_calls: vec![ToolCall {
                    namespace: None,
                    id: "rn_1".into(),
                    name: "t".into(),
                    arguments: arguments.into(),
                }],
                model_id: None,
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::tool_result("rn_1", "ok"),
        ])
        .with_model("claude-sonnet-5");
        let json = serde_json::to_value(build_messages_request(&req)).unwrap();
        let assistant = json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("assistant message: {json:#}");
        assistant["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "tool_use")
            .expect("tool_use block: {json:#}")["input"]
            .clone()
    }

    assert_eq!(tool_use_input("[]"), serde_json::json!({}));
    assert_eq!(tool_use_input("\"str\""), serde_json::json!({}));
    assert_eq!(tool_use_input("123"), serde_json::json!({}));
    // The pre-existing unparseable arm keeps its `{}` degradation
    // (xli parity, wire.rs:173 — a warn now accompanies it).
    assert_eq!(tool_use_input("{not json"), serde_json::json!({}));
    // Object-shaped arguments pass through untouched.
    assert_eq!(tool_use_input(r#"{"a":1}"#), serde_json::json!({"a": 1}));
}

/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/bedrock.rs :: image_data_uri_is_required_and_preserved (re-expressed; Bedrock wire evidence — softened: the source's hard reject is transport-specific, Anthropic accepts URL sources, so invalid references degrade to a labeled text fallback)
/// A well-formed `data:<media_type>;base64,<data>` URI with a union media
/// type (pin Base64ImageSource.media_type,
/// wirejig/refs/anthropic@d3d5028 messages.ts:204) is preserved exactly —
/// media type extracted, no silent default; http(s) URLs pass through as Url
/// sources; everything else degrades to the text fallback.
#[test]
fn image_data_uri_is_required_and_preserved() {
    fn image_block(url: &str) -> serde_json::Value {
        let req = ConversationRequest::from_items(vec![ConversationItem::User(UserItem {
            content: vec![ContentPart::Image { url: url.into() }],
            ..Default::default()
        })])
        .with_model("claude-sonnet-5");
        serde_json::to_value(build_messages_request(&req)).unwrap()["messages"][0]["content"][0]
            .clone()
    }

    // The source's positive arm: a valid png data URI is preserved.
    let good = image_block("data:image/png;base64,iVBORw0KGgo=");
    assert_eq!(good["type"], "image");
    assert_eq!(good["source"]["type"], "base64");
    assert_eq!(good["source"]["media_type"], "image/png");
    assert_eq!(good["source"]["data"], "iVBORw0KGgo=");

    // Every union media type parses, extracted exactly (no silent default).
    for media_type in ["image/jpeg", "image/png", "image/gif", "image/webp"] {
        let block = image_block(&format!("data:{media_type};base64,AAA="));
        assert_eq!(block["type"], "image", "{media_type}: {block:#}");
        assert_eq!(block["source"]["media_type"], media_type);
        assert_eq!(block["source"]["data"], "AAA=");
    }

    // http(s) URLs pass through (Anthropic accepts URL sources).
    let url = image_block("https://example.com/a.png");
    assert_eq!(url["type"], "image");
    assert_eq!(url["source"]["type"], "url");
    assert_eq!(url["source"]["url"], "https://example.com/a.png");

    // Out-of-union media type degrades to the text fallback (gap 11).
    let out_of_union = image_block("data:image/svg+xml;base64,PHN2Zz4=");
    assert_eq!(out_of_union["type"], "text");
    assert_eq!(
        out_of_union["text"],
        "[invalid image: data:image/svg+xml;base64,PHN2Zz4=]"
    );

    // Malformed data URI (no `;base64,` marker) degrades to the text fallback.
    let malformed = image_block("data:image/png");
    assert_eq!(malformed["type"], "text");
    assert_eq!(malformed["text"], "[invalid image: data:image/png]");
}

/// Fresh-written: R3 unified parse on the tool-result image path (spec §4
/// fresh list). The two pre-MW-2 paths diverged — the tool-result path
/// misclassified non-base64 `data:` URIs as Url sources and accepted
/// out-of-union media types; one helper now serves both user content and
/// tool-result images.
#[test]
fn tool_result_images_use_unified_source_parse() {
    let req = ConversationRequest::from_items(vec![
        assistant_with_calls(&[("tr_1", "t")]),
        ConversationItem::ToolResult(ToolResultItem {
            tool_call_id: "tr_1".to_string(),
            content: "output".into(),
            images: vec![
                ContentPart::Image {
                    url: "data:image/jpeg;base64,AAA=".into(),
                },
                ContentPart::Image {
                    url: "data:image/svg+xml;base64,PHN2Zz4=".into(),
                },
                ContentPart::Image {
                    url: "https://example.com/pic.png".into(),
                },
            ],
            is_error: false,
            repair: None,
        }),
    ])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let tr_block = &json["messages"][2]["content"][0];
    assert_eq!(tr_block["type"], "tool_result");
    let inner = tr_block["content"].as_array().unwrap();
    assert_eq!(inner[0]["type"], "text");
    assert_eq!(inner[1]["type"], "image");
    assert_eq!(inner[1]["source"]["type"], "base64");
    assert_eq!(inner[1]["source"]["media_type"], "image/jpeg");
    assert_eq!(inner[2]["type"], "text");
    assert_eq!(
        inner[2]["text"],
        "[invalid image: data:image/svg+xml;base64,PHN2Zz4=]"
    );
    assert_eq!(inner[3]["type"], "image");
    assert_eq!(inner[3]["source"]["type"], "url");
    assert_eq!(inner[3]["source"]["url"], "https://example.com/pic.png");
}

/// Fresh-written: R3 gap-11 recorded note — the unknown-scheme fallback text
/// changes from `"[image: …]"` to `"[invalid image: …]"` so every degraded
/// image reference carries the same invalid label.
#[test]
fn unknown_scheme_image_fallback_text_is_invalid_label() {
    let req = ConversationRequest::from_items(vec![ConversationItem::User(UserItem {
        content: vec![ContentPart::Image {
            url: "ftp://example.com/x.png".into(),
        }],
        ..Default::default()
    })])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    let block = &json["messages"][0]["content"][0];
    assert_eq!(block["type"], "text");
    assert_eq!(block["text"], "[invalid image: ftp://example.com/x.png]");
}

// ============================================================================
// (h) R8 — model-identity thinking invalidation (MW-2)
// ============================================================================

fn r8_fixture(model_id: Option<&str>, request_model: Option<&str>) -> ConversationRequest {
    let mut req = ConversationRequest::from_items(vec![
        ConversationItem::user("read the file"),
        // Producer order (apex r15 addendum 5): reasoning before its assistant.
        reasoning_sibling("rs_1", "thinking text", Some("sig_rt_1")),
        ConversationItem::Assistant(AssistantItem {
            content: "portable answer".into(),
            tool_calls: vec![ToolCall {
                namespace: None,
                id: "rt_1".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"x"}"#.into(),
            }],
            model_id: model_id.map(str::to_string),
            model_fingerprint: None,
            reasoning_effort: None,
        }),
        ConversationItem::tool_result("rt_1", "file contents"),
    ]);
    req.model = request_model.map(str::to_string);
    req
}

fn r8_assistant_blocks(req: &ConversationRequest) -> Vec<serde_json::Value> {
    let json = serde_json::to_value(build_messages_request(req)).unwrap();
    let messages = json["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant message: {json:#}");
    assistant["content"].as_array().unwrap().clone()
}

/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs :: identity_mismatch_falls_back_to_portable_text_and_tool_calls (re-expressed; Pi wire evidence — endpoint identity mapped to model-id identity: grok has no endpoint-identity field, and every messages row resolves to the single proxy endpoint, so the catalog slug IS the identity)
/// A non-Claude owner on a Claude request replays its portable text + tool
/// calls but NOT its signed thinking. Claude-to-Claude forwarding is
/// `thinking_run_t3_claude_to_claude_thinking_forwarded` (ruling 14 item 3).
#[test]
fn identity_mismatch_falls_back_to_portable_text_and_tool_calls() {
    let req = r8_fixture(Some("gpt-5.4"), Some("claude-sonnet-5"));
    let blocks = r8_assistant_blocks(&req);
    assert!(
        blocks
            .iter()
            .any(|b| b["type"] == "text" && b["text"] == "portable answer"),
        "portable text is retained: {blocks:?}"
    );
    assert!(
        blocks.iter().any(|b| b["type"] == "tool_use"),
        "tool calls are retained: {blocks:?}"
    );
    assert!(
        blocks.iter().all(|b| b["type"] != "thinking"),
        "mismatched-model thinking is suppressed: {blocks:?}"
    );
}

/// Fresh-written: R8 negative arm — a MATCHED model_id (or the request's own
/// slug) leaves MW-1's rules unchanged: the signed sibling Reasoning still
/// survives the latest-assistant strip as the verbatim (text, signature)
/// pair.
#[test]
fn r8_matched_model_thinking_unaffected() {
    let req = r8_fixture(Some("claude-sonnet-5"), Some("claude-sonnet-5"));
    let blocks = r8_assistant_blocks(&req);
    let thinking = blocks
        .iter()
        .find(|b| b["type"] == "thinking")
        .expect("matched-model thinking survives: {blocks:?}");
    assert_eq!(thinking["thinking"], "thinking text");
    assert_eq!(thinking["signature"], "sig_rt_1");
}

/// t4″ (øp 08:19 ET; supersedes the r14 owner-None forward): a signed block
/// whose only following assistant has `model_id: None` has no `Some` owner
/// (skip-None finds none), so it is suppressed on a Messages request. The
/// portable text and tool_use stand.
#[test]
fn r8_none_model_id_signed_suppressed() {
    let req = r8_fixture(None, Some("claude-sonnet-5"));
    let blocks = r8_assistant_blocks(&req);
    assert!(
        blocks.iter().all(|b| b["type"] != "thinking"),
        "None model_id, no Some owner: signed thinking is suppressed: {blocks:?}"
    );
    assert!(blocks.iter().any(|b| b["type"] == "tool_use"), "{blocks:?}");
}

/// Fresh-written: R8 no-op guard — a None/empty request model makes the whole
/// rule a no-op: even a mismatched-looking model_id must NOT strip signed
/// thinking (a None-model request is invalid anyway, and the guard must not
/// silently destroy verbatim reasoning).
#[test]
fn r8_none_request_model_is_noop() {
    let req = r8_fixture(Some("claude-opus-9"), None);
    let blocks = r8_assistant_blocks(&req);
    assert!(
        blocks.iter().any(|b| b["type"] == "thinking"),
        "None request model: the suppression flag must be inert: {blocks:?}"
    );
}

// ============================================================================
// (i) MW-2 D6 — golden G
// ============================================================================

/// The MW-2 D6 fixture (spec D6, revised per gap 7): exercises R1+R2+R3+R7+R8
/// in one body (R4 is response-side — its own deserialize tests, not this
/// golden). user(image) → other-Claude assistant + tool_call with
/// parseable non-object arguments `[]`, preceded by its signed Reasoning
/// (forwarded: both Claude) → compaction carrier (raw sentinel never surfaces) → tool_result → user.
/// claude-sonnet-5; effort=None; max_tokens SET.
fn fixture_g() -> ConversationRequest {
    ConversationRequest {
        items: vec![
            ConversationItem::User(UserItem {
                content: vec![
                    ContentPart::Text {
                        text: "what's in the file?".into(),
                    },
                    ContentPart::Image {
                        url: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==".into(),
                    },
                ],
                ..Default::default()
            }),
            // Producer order (apex r15 addendum 5): the reasoning is stored
            // before its assistant. The A-then-R shape is guarded by
            // thinking_run_f1b_merged_assistants_keep_arrival_order.
            reasoning_sibling("rs_g1", "weighing how to read it", Some("sig_g1")),
            ConversationItem::Assistant(AssistantItem {
                content: "let me check".into(),
                tool_calls: vec![ToolCall {
                    namespace: None,
                    id: "call_g1".into(),
                    name: "read_file".into(),
                    arguments: "[]".into(), // parseable NON-object: R2's {} coercion is in the bytes
                }],
                model_id: Some("claude-opus-9".into()), // other Claude: R8 forwards the sibling thinking
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                    id: "cmp_g1".to_string(),
                    raw: serde_json::json!({
                        "type": "compaction",
                        "id": "cmp_g1",
                        "encrypted_content": "RAW-SENTINEL-BLOB-000"
                    }),
                    cross_provider_fallback: None,
                    mint_tag: None,
                }),
            }),
            ConversationItem::tool_result("call_g1", "fn main() {}"),
            ConversationItem::user("summarize it"),
        ],
        model: Some("claude-sonnet-5".to_string()),
        reasoning_effort: None,
        max_output_tokens: Some(4096),
        ..Default::default()
    }
}

/// Fresh-written: MW-2 spec D6 (gap 7) — checked-in golden of
/// `serde_json::to_string(&MessagesRequest)` for fixture G (R1+R2+R3+R7+R8 in
/// one body; R4 is response-side and out of this golden). Re-baselining is
/// allowed only on a pipeline-stage change, disclosed in the commit body.
#[test]
fn d6_golden_g_serialization_holds() {
    let json = serde_json::to_string(&build_messages_request(&fixture_g())).unwrap();
    let golden = include_str!("../../testdata/messages_golden_g.json");
    assert_eq!(
        json, golden,
        "MW-2 D6 golden G drifted. Re-baselining is allowed only when a
         pipeline stage changes (spec D6); every such change must be
         disclosed in the commit body."
    );
}

/// Fresh-written: MW-2 spec D6 (gap 7) + A4 — fixture-G invariants: the SET
/// max_tokens carries the request value (D4 ruling: explicit budget), R1 merge
/// → 3 messages, R7 sentinel absent + safe label present, the Claude-owned
/// sibling thinking is forwarded, R2 parseable non-object args in the bytes,
/// R3 base64 preserved, MW-1 rule 3 + the hoist invariant.
#[test]
fn d6_golden_g_invariants() {
    let req = fixture_g();
    // D6 invariants
    assert_eq!(req.model.as_deref(), Some("claude-sonnet-5"));
    assert!(req.reasoning_effort.is_none());
    assert_eq!(req.max_output_tokens, Some(4096), "G has max_tokens SET");

    let req_built = build_messages_request(&req);
    let json = serde_json::to_string(&req_built).unwrap();

    assert_eq!(
        req_built.max_tokens(),
        4096,
        "max_tokens carries the request value"
    );
    assert_eq!(
        req_built.messages().len(),
        3,
        "R1 merge: user / assistant / merged user — {req_built:?}"
    );
    assert!(
        !json.contains("RAW-SENTINEL-BLOB-000"),
        "R7: the carrier's raw payload must never surface in the body"
    );
    assert!(
        json.contains("[OpenAI compacted context]"),
        "R7: the compaction carrier renders its safe fallback label"
    );
    assert!(
        json.contains("\"thinking\":\"weighing how to read it\""),
        "R8: Claude-owned sibling thinking is forwarded on a Claude request"
    );
    assert!(
        json.contains("\"signature\":\"sig_g1\""),
        "R8: the forwarded signature rides unchanged"
    );
    assert!(
        json.contains("\"input\":{}"),
        "R2: the parseable non-object arguments [] must serialize as {{}}"
    );
    assert!(
        json.contains("iVBORw0KGgoAAAANSUhEUg=="),
        "R3: the base64 image data is preserved in the bytes"
    );
    assert_adjacency_invariant(req_built.messages());
    // MW-1 invariants (A4): not ending on assistant (rule 3), tool_result
    // hoisted to the front of the merged user message. The sibling thinking
    // is a signed Claude-owned pair on a closed turn under the cap, so the
    // oldest-prefix replay keeps it.
    let last = req_built.messages().last().unwrap();
    assert!(
        matches!(last.role, crate::messages::MessageRole::User),
        "G does not end on assistant"
    );
    let merged = blocks_of(last);
    assert!(
        matches!(
            merged.first(),
            Some(crate::messages::ContentBlock::ToolResult { .. })
        ),
        "hoist: the merged user message leads with the tool_result: {merged:?}"
    );
}

// ============================================================================
// (j) MW-2 R5-R7 — item-kind audit + carrier guards
// ============================================================================

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/src/wire.rs :: tools_to_anthropic_format (fresh pin, no xli test of this exact shape: the drop IS the xli parity — the catch-all `_ => Vec::new()` at :974, NOT the doc at :885-894 which names web_search; parity basis is the code, gap 12). Pins CURRENT grok behavior per spec R5/D5: hosted tools are dropped from the messages body, silently (pure builder — no error/notice channel).
#[test]
fn hosted_tools_dropped_from_messages_body() {
    let hosted = vec![HostedTool::WebSearch { options: None }];
    let plain = ToolSpec {
        name: "read_file".into(),
        description: Some("read a file".into()),
        parameters: serde_json::json!({ "type": "object" }),
        exposure: ToolExposure::default(),

        namespace: None,
    };

    // Hosted-only request: the `tools` field is absent from the body entirely.
    let hosted_only = ConversationRequest {
        items: vec![ConversationItem::user("find me stuff")],
        model: Some("claude-sonnet-5".to_string()),
        hosted_tools: hosted.clone(),
        ..Default::default()
    };
    let json = serde_json::to_string(&build_messages_request(&hosted_only)).unwrap();
    assert!(
        !json.contains("\"tools\""),
        "R5: hosted-only request carries no tools field: {json}"
    );
    assert!(
        !json.contains("web_search"),
        "R5: the hosted web_search must be absent from the body: {json}"
    );

    // Hosted + plain: the plain tool maps, the hosted one does not.
    let mixed = ConversationRequest {
        items: vec![ConversationItem::user("find me stuff")],
        model: Some("claude-sonnet-5".to_string()),
        hosted_tools: hosted,
        tools: vec![plain],
        ..Default::default()
    };
    let json = serde_json::to_string(&build_messages_request(&mixed)).unwrap();
    assert!(
        json.contains("read_file"),
        "R5: ordinary tools still map 1:1: {json}"
    );
    assert!(
        !json.contains("web_search"),
        "R5: the hosted web_search is dropped beside plain tools: {json}"
    );
}

/// Fresh-written: MW-2 spec R7 carrier guard (P2.1 is our own port — no source
/// equivalent). A `BackendToolCall(CodexRawInput{type: compaction})` item maps
/// to assistant text via `text_summary()`, which returns ONLY the
/// cross-provider fallback or the safe "[OpenAI compacted context]" label — a
/// sentinel embedded in the raw provider payload must never reach the
/// serialized messages body.
#[test]
fn backend_toolcall_compaction_carrier_never_surfaces_raw_sentinel() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("what did we compact?"),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                    id: "cmp_guard_1".to_string(),
                    raw: serde_json::json!({
                        "type": "compaction",
                        "id": "cmp_guard_1",
                        "encrypted_content": "CARRIER-SENTINEL-BLOB-DEADBEEF"
                    }),
                    cross_provider_fallback: None,
                    mint_tag: None,
                }),
            }),
        ],
        model: Some("claude-sonnet-5".to_string()),
        ..Default::default()
    };
    let json = serde_json::to_string(&build_messages_request(&req)).unwrap();
    assert!(
        !json.contains("CARRIER-SENTINEL-BLOB-DEADBEEF"),
        "R7: the carrier's raw payload must never surface in the body: {json}"
    );
    assert!(
        json.contains("[OpenAI compacted context]"),
        "R7: the compaction carrier renders its safe fallback label: {json}"
    );
}

/// Fresh-written: MW-2 spec R7 carrier guard (2) — a message-type carrier
/// (`raw.type == "message"`) renders as LABELED plaintext: the retained
/// context text is inlined under the role label, never as raw provider shape.
#[test]
fn backend_toolcall_message_carrier_renders_labeled_plaintext() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("remember that note"),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                    id: "msg_guard_1".to_string(),
                    raw: serde_json::json!({
                        "type": "message",
                        "role": "user",
                        "content": "deploy freeze on friday"
                    }),
                    cross_provider_fallback: None,
                    mint_tag: None,
                }),
            }),
        ],
        model: Some("claude-sonnet-5".to_string()),
        ..Default::default()
    };
    let json = serde_json::to_string(&build_messages_request(&req)).unwrap();
    assert!(
        json.contains("[OpenAI retained user context] deploy freeze on friday"),
        "R7: the message carrier renders labeled plaintext: {json}"
    );
    assert!(
        !json.contains("msg_guard_1"),
        "R7: the raw carrier item (id) must not leak into the body: {json}"
    );
}

// ============================================================================
// (k) GAP-B4 — is_error on failed tool results (TOOLRES-ERROR-1)
// ============================================================================

/// Fresh-written: spec L3898-3902 (GAP-B4) — a failed tool result
/// (`ToolResultItem.is_error == true`) projects `"is_error": true` on the
/// wire `tool_result` block.
#[test]
fn tool_result_error_projects_is_error_true() {
    let req = ConversationRequest::from_items(vec![
        assistant_with_calls(&[("call_1", "t")]),
        ConversationItem::ToolResult(ToolResultItem {
            tool_call_id: "call_1".to_string(),
            content: "boom".into(),
            images: Vec::new(),
            is_error: true,
            repair: None,
        }),
    ])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_value(build_messages_request(&req)).unwrap();
    // Leading-assistant repair inserts a `[Continue]` user message, so the
    // tool_result lands on messages[2] (house convention, cf.
    // tool_result_images_use_unified_source_parse).
    let tr_block = &json["messages"][2]["content"][0];
    assert_eq!(tr_block["type"], "tool_result");
    assert_eq!(
        tr_block
            .get("is_error")
            .and_then(serde_json::Value::as_bool),
        Some(true),
        "failed tool result must project is_error: true; got: {tr_block:#}"
    );
}

/// Fresh-written: spec L3898-3902 (GAP-B4) — successful (and
/// unspecified-success) tool results OMIT the `is_error` key entirely; the
/// wire never emits `"is_error": false`. Structured check: parse the
/// serialized request back, walk every user-message content block, and
/// assert no `tool_result` block carries the `is_error` key (absent, not
/// `false`) — no substring matching.
#[test]
fn success_tool_result_omits_is_error_key() {
    let req = ConversationRequest::from_items(vec![
        assistant_with_calls(&[("call_1", "t")]),
        ConversationItem::tool_result("call_1", "all good"),
    ])
    .with_model("claude-sonnet-5");

    let json = serde_json::to_string(&build_messages_request(&req)).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let mut tool_result_blocks = 0usize;
    for msg in value["messages"]
        .as_array()
        .expect("request must carry a messages array")
    {
        if msg["role"] != "user" {
            continue;
        }
        let Some(blocks) = msg["content"].as_array() else {
            continue;
        };
        for block in blocks {
            if block["type"] == "tool_result" {
                tool_result_blocks += 1;
                assert!(
                    !block
                        .as_object()
                        .expect("a content block must be an object")
                        .contains_key("is_error"),
                    "success-only tool_result block must omit the is_error key entirely: {block:?}"
                );
            }
        }
    }
    assert!(
        tool_result_blocks > 0,
        "the walk must find the tool_result block it pins: {json}"
    );
}

// ============================================================================
// apex-ayl.89 (COMPACT-N3-1) — C3c RED phase
// ============================================================================

/// apex-ayl.89 (RED 1 helper): per-user-message content blocks of a
/// projected request — text blocks verbatim, tool_result blocks labeled.
fn compactn3_user_block_texts(projected: &crate::messages::MessagesRequest) -> Vec<Vec<String>> {
    projected
        .messages()
        .iter()
        .filter(|m| m.role == crate::messages::MessageRole::User)
        .map(|m| match &m.content {
            crate::messages::MessageContent::Blocks(blocks) => blocks
                .iter()
                .map(|b| match b {
                    crate::messages::ContentBlock::Text { text, .. } => text.clone(),
                    crate::messages::ContentBlock::ToolResult { .. } => "[tool_result]".to_string(),
                    _ => "[non-text]".to_string(),
                })
                .collect(),
            crate::messages::MessageContent::Text(t) => vec![t.clone()],
        })
        .collect()
}

/// The pinned frozen-checkpoint 5-item shape (dogfood session
/// 01a0b095-fa5e-7590-9533-ae51c9634c45): System 5,888 B + four adjacent
/// User items at the checkpoint piece sizes (CM 3,981 / REAL 104 /
/// CM 18,940 / SR 23,376).
fn compactn3_pinned_items() -> Vec<ConversationItem> {
    vec![
        ConversationItem::system("A".repeat(5_888)),
        ConversationItem::user_meta("B".repeat(3_981)),
        ConversationItem::user("C".repeat(104)),
        ConversationItem::user_meta("D".repeat(18_940)),
        ConversationItem::system_reminder("E".repeat(23_376)),
    ]
}

/// apex-ayl.89 (RED 1a — I2/I3): the pinned 5-item shape must project to
/// FOUR separate user messages under C3c (the CM | REAL | CM | SR run
/// splits on class change), each far under the N3 per-item cap; a later
/// REAL prompt ("sitrep?") is its own message (I3) and the caps stay Ok.
///
/// PRE-CUT: R1 coalesces the 4-user run into ONE message — the failing
/// assertion below is the SHAPE predicate, not N3.
#[test]
fn compactn3_pinned_shape_projects_four_user_messages() {
    let items = compactn3_pinned_items();
    let projected = build_messages_request(&ConversationRequest {
        items: items.clone(),
        model: Some("claude-sonnet-5".to_string()),
        ..Default::default()
    });

    // I2: four separate user messages at the pinned piece sizes.
    let user_blocks = compactn3_user_block_texts(&projected);
    assert_eq!(
        user_blocks.len(),
        4,
        "the CM | REAL | CM | SR run must project as 4 user messages (C3c class-scoped flush, apex-ayl.89); got {user_blocks:?}"
    );
    let sizes: Vec<usize> = user_blocks.iter().map(|b| b[0].len()).collect();
    assert_eq!(
        sizes,
        vec![3_981, 104, 18_940, 23_376],
        "each pinned metadata piece must stay its own sub-cap message"
    );

    // N3: post-cut every pinned piece is sub-cap, so the full gate is Ok.
    // (Pre-cut this is unreachable — the shape assertion fails first.)
    crate::request_validation::validate_and_encode_messages_request(&projected)
        .expect("post-cut: every pinned piece is sub-cap, so the full gate must be Ok");

    // I3: the next REAL prompt appended to the same run is its own
    // message and the caps stay Ok.
    let mut items2 = items;
    items2.push(ConversationItem::user("sitrep?"));
    let projected2 = build_messages_request(&ConversationRequest {
        items: items2,
        model: Some("claude-sonnet-5".to_string()),
        ..Default::default()
    });
    let user_blocks2 = compactn3_user_block_texts(&projected2);
    assert_eq!(
        user_blocks2.len(),
        5,
        "the appended real prompt must be a 5th user message (I3)"
    );
    assert_eq!(
        user_blocks2.last().unwrap()[0],
        "sitrep?",
        "the real prompt must never re-absorb the metadata run (I3)"
    );
    crate::request_validation::validate_and_encode_messages_request(&projected2)
        .expect("I3: the appended real prompt keeps the request sub-cap");
}

/// apex-ayl.89 (RED 1b helper): the ≥3 non-CM parity shapes (fix-pass 1
/// m6). None carries a CompactionMeta item — under C3c their projections
/// must stay BYTE-IDENTICAL to the pre-cut output (I1, zero re-pins).
fn compactn3_parity_shapes() -> Vec<(&'static str, ConversationRequest)> {
    vec![
        (
            "p1_alternation",
            ConversationRequest::from_items(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::assistant("hi"),
                ConversationItem::user("world"),
                ConversationItem::assistant("bye"),
            ])
            .with_model("claude-sonnet-5"),
        ),
        (
            // R1 core: adjacent REAL users coalesce — C3c must not split.
            "p2_adjacent_real_users",
            ConversationRequest::from_items(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("one"),
                ConversationItem::user("two"),
                ConversationItem::assistant("reply"),
            ])
            .with_model("claude-sonnet-5"),
        ),
        (
            // A non-CM synthetic (SystemReminder) inside a user run:
            // pre-cut it coalesces with the real items; C3c must keep
            // that byte-for-byte (no CM in the run ⇒ no class flush).
            "p3_reminder_in_user_run",
            ConversationRequest::from_items(vec![
                ConversationItem::user("a"),
                ConversationItem::system_reminder("r"),
                ConversationItem::user("b"),
                assistant_with_calls(&[("p3_1", "read_file")]),
                ConversationItem::tool_result("p3_1", "ok"),
                ConversationItem::assistant("done"),
            ])
            .with_model("claude-sonnet-5"),
        ),
        (
            // System-boundary flush mid-run + tool round-trip.
            "p4_system_boundary_flush",
            ConversationRequest::from_items(vec![
                ConversationItem::user("q1"),
                assistant_with_calls(&[("p4_1", "t")]),
                ConversationItem::tool_result("p4_1", "r1"),
                ConversationItem::system("mid"),
                ConversationItem::user("q2"),
            ])
            .with_model("claude-sonnet-5"),
        ),
    ]
}

/// apex-ayl.89 (RED 1b — I1 parity guard): the projections of the four
/// non-CM shapes from `compactn3_parity_shapes()`, captured PRE-CUT and
/// pinned byte-for-byte (fix-pass 1 m6: ≥3 shapes). C3c must not change
/// any run that contains no CompactionMeta item — these projections stay
/// BYTE-IDENTICAL post-cut (zero re-pins; any drift fails here).
#[test]
fn compactn3_non_cm_shapes_byte_identical_to_pre_cut() {
    let mut joined = String::new();
    for (name, req) in compactn3_parity_shapes() {
        joined.push_str(&format!(
            "{name}\t{}\n",
            serde_json::to_string(&build_messages_request(&req)).unwrap()
        ));
    }
    assert_eq!(
        joined,
        r#"p1_alternation	{"model":"claude-sonnet-5","messages":[{"role":"user","content":[{"type":"text","text":"hello"}]},{"role":"assistant","content":[{"type":"text","text":"hi"}]},{"role":"user","content":[{"type":"text","text":"world","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"bye"}]},{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]}],"max_tokens":128000,"system":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}]}
p2_adjacent_real_users	{"model":"claude-sonnet-5","messages":[{"role":"user","content":[{"type":"text","text":"one"},{"type":"text","text":"two","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"reply"}]},{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]}],"max_tokens":128000,"system":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}]}
p3_reminder_in_user_run	{"model":"claude-sonnet-5","messages":[{"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"r"},{"type":"text","text":"b"}]},{"role":"assistant","content":[{"type":"tool_use","id":"p3_1","name":"read_file","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"p3_1","content":"ok","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"done"}]},{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]}],"max_tokens":128000}
p4_system_boundary_flush	{"model":"claude-sonnet-5","messages":[{"role":"user","content":[{"type":"text","text":"q1","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"tool_use","id":"p4_1","name":"t","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"p4_1","content":"r1"}]},{"role":"user","content":[{"type":"text","text":"q2","cache_control":{"type":"ephemeral"}}]}],"max_tokens":128000,"system":[{"type":"text","text":"mid","cache_control":{"type":"ephemeral"}}]}
"#,
        "a non-CM projection drifted from its pre-cut bytes (I1 parity, apex-ayl.89)"
    );
}

// ============================================================================
// MGW F2 (apex-ayl.113) — top_k / stop_sequences / metadata.user_id on the
// Messages wire (typed-unread class): producer threading + gate parity.
// ============================================================================

#[test]
fn mgw_f2_top_k_threads_to_the_wire() {
    // U-RED-1 (producer half): ConversationRequest.top_k reaches the
    // MessagesRequest and serializes.
    let mut req = messages_test_request(None);
    req.top_k = Some(40);
    let msgs = build_messages_request(&req);
    assert_eq!(msgs.top_k(), Some(40), "top_k must thread producer -> wire");
    let json = serde_json::to_value(&msgs).unwrap();
    assert_eq!(
        json.pointer("/top_k").and_then(|v| v.as_u64()),
        Some(40),
        "top_k must serialize on the wire: {json:#}"
    );
}

#[test]
fn mgw_f2_stop_sequences_thread_to_the_wire() {
    // U-RED-2 (producer half): the split Vec<String> (config layer owns the
    // split) threads through unchanged.
    let mut req = messages_test_request(None);
    req.stop_sequences = Some(vec!["MGW-STOPSEQ-END".to_owned()]);
    let msgs = build_messages_request(&req);
    assert_eq!(
        msgs.stop_sequences(),
        Some(std::slice::from_ref(&"MGW-STOPSEQ-END".to_owned())),
        "stop_sequences must thread producer -> wire"
    );
    let json = serde_json::to_value(&msgs).unwrap();
    assert_eq!(
        json.pointer("/stop_sequences/0").and_then(|v| v.as_str()),
        Some("MGW-STOPSEQ-END"),
        "stop_sequences must serialize on the wire: {json:#}"
    );
}

#[test]
fn mgw_f2_default_request_keeps_new_keys_absent() {
    // U-PARITY-2 (default-off byte parity, green both sides): none of the
    // three new params set ⇒ no top_k / stop_sequences / metadata keys in
    // the projected body (standalone builder use stays pre-cut-identical).
    let req = messages_test_request(None);
    let msgs = build_messages_request(&req);
    assert!(msgs.top_k().is_none());
    assert!(msgs.stop_sequences().is_none());
    assert!(msgs.metadata().is_none());
    let json = serde_json::to_value(&msgs).unwrap();
    assert!(json.get("top_k").is_none(), "no top_k key: {json:#}");
    assert!(
        json.get("stop_sequences").is_none(),
        "no stop_sequences key: {json:#}"
    );
    assert!(json.get("metadata").is_none(), "no metadata key: {json:#}");
}

#[test]
fn mgw_f2_thinking_top_k_gate_still_live() {
    // U-PARITY-1 (gate regression pin, green both sides): Gate 4/5 already
    // rejects thinking × top_k locally pre-HTTP (closed-set obligations).
    use crate::messages::{MessageContent, MessageRole, ThinkingConfig};
    use crate::request_builder::{DraftMessagesRequest, MessagesRequestBuilder};
    use crate::request_validation::RequestValidationError;
    for thinking in [
        ThinkingConfig::Enabled { budget_tokens: 500 },
        ThinkingConfig::Adaptive { display: None },
    ] {
        let mut sequence = crate::request_builder::DraftMessageSequence::new();
        sequence
            .push_message(crate::messages::Message {
                role: MessageRole::User,
                content: MessageContent::Text("hi".to_owned()),
            })
            .expect("user-first message is legal");
        let request = MessagesRequestBuilder::new()
            .model("test-model".to_owned())
            .message_sequence(sequence)
            .max_tokens(1000)
            .thinking(thinking)
            .top_k(Some(40))
            .build()
            .expect("builder is pre-validate");
        let err = DraftMessagesRequest::new(request)
            .validate()
            .expect_err("Gate 4 must fire pre-HTTP");
        assert_eq!(
            err,
            RequestValidationError::MutuallyExclusiveFields {
                a: "thinking",
                b: "top_k",
            },
            "Gate 4 must reject thinking x top_k pre-HTTP"
        );
    }
}

// ============================================================================
// MGW F5 (apex-ayl.114) — tool control: disable_parallel_tool_use +
// ToolChoice none + per-tool cache_control (typed-unread class, F5 cut).
// ============================================================================

#[test]
fn mgw_f5_u_red_3_none_choice_maps_to_none_param() {
    // U-RED-3 (true runtime RED): ConversationToolChoice::None must map to
    // ToolChoiceParam::None and serialize {"type":"none"} — the None->Auto
    // fallback dies (SDD §3.5; docs GA L1372-1376). Pre-cut the fallback
    // emits {"type":"auto"} ⇒ this assert FAILS on a pre-cut build.
    let mut req = messages_test_request(None);
    req.tool_choice = Some(ConversationToolChoice::None);
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    assert_eq!(
        json.pointer("/tool_choice"),
        Some(&serde_json::json!({"type": "none"})),
        "None choice must serialize type=none (fallback dies): {json:#}"
    );
}

#[test]
fn mgw_f5_u_parity_2_compaction_shape_carries_type_none() {
    // U-PARITY-2 (SDD §3.6, binding): the compaction summary call
    // (session_compact.rs:517) emits ConversationToolChoice::None. Pre-cut
    // the wire carried {"type":"auto"} (the fallback); post-cut
    // {"type":"none"} — STRICTER and docs-correct (a summary call must not
    // invoke tools). Compaction-shaped conversation (tool round-trip +
    // system boundary) so the pin exercises the real projection path.
    let mut req = ConversationRequest::from_items(vec![
        ConversationItem::user("q1"),
        assistant_with_calls(&[("c1", "read_file")]),
        ConversationItem::tool_result("c1", "ok"),
        ConversationItem::system("mid"),
        ConversationItem::user("summarize"),
    ])
    .with_model("test-model");
    req.tool_choice = Some(ConversationToolChoice::None);
    let json = serde_json::to_value(&build_messages_request(&req)).unwrap();
    assert_eq!(
        json.pointer("/tool_choice"),
        Some(&serde_json::json!({"type": "none"})),
        "compaction shape must carry {{\"type\":\"none\"}} post-cut: {json:#}"
    );
}

#[test]
fn mgw_f5_u_parity_1_default_row_serialization_neutral() {
    // U-PARITY-1 (green BOTH sides — the MW-2 byte-parity proof): a default
    // row (no F5 keys set) serializes byte-identically pre/post cut.
    // (a) Auto choice: the pre-cut unit variant serializes {"type":"auto"};
    // post-cut Auto { disable_parallel_tool_use: None } must too (the
    // unit->struct variant change is serialization-neutral for None dptu).
    // (b) No choice + no toggle: the tool_choice key stays ABSENT.
    let mut req = messages_test_request(None);
    req.tool_choice = Some(ConversationToolChoice::Auto);
    let json = serde_json::to_value(&build_messages_request(&req)).unwrap();
    assert_eq!(
        json.pointer("/tool_choice"),
        Some(&serde_json::json!({"type": "auto"})),
        "Auto must stay type=auto with no toggle (byte parity): {json:#}"
    );
    let req_none = messages_test_request(None);
    let json_none = serde_json::to_value(&build_messages_request(&req_none)).unwrap();
    assert!(
        json_none.get("tool_choice").is_none(),
        "no choice + no toggle ⇒ tool_choice key absent (pre-cut parity): {json_none:#}"
    );
}

#[test]
fn mgw_f5_u_red_1_dptu_with_no_choice_emits_explicit_auto() {
    // U-RED-1 (compile RED pre-cut): operator declared the toggle with no
    // explicit choice ⇒ emit explicit auto (behavior-preserving — auto is
    // the default) carrying the toggle (SDD §3.5 None arm).
    let mut req = messages_test_request(None);
    req.disable_parallel_tool_use = Some(true);
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    assert_eq!(
        json.pointer("/tool_choice"),
        Some(&serde_json::json!({
            "type": "auto",
            "disable_parallel_tool_use": true
        })),
        "dptu with no choice must emit explicit auto carrying the toggle: {json:#}"
    );
}

#[test]
fn mgw_f5_u_red_2_function_threads_dptu_including_explicit_false() {
    // U-RED-2 (compile RED pre-cut): the toggle threads onto an explicit
    // Tool choice; dptu = Some(false) emits explicit false (config
    // fidelity — a false the operator set is NOT the same as absent).
    for (dptu, expected) in [
        (
            Some(true),
            serde_json::json!({
                "type": "tool",
                "name": "x",
                "disable_parallel_tool_use": true
            }),
        ),
        (
            Some(false),
            serde_json::json!({
                "type": "tool",
                "name": "x",
                "disable_parallel_tool_use": false
            }),
        ),
    ] {
        let mut req = messages_test_request(None);
        req.tool_choice = Some(ConversationToolChoice::Function("x".to_owned()));
        req.disable_parallel_tool_use = dptu;
        let msgs = build_messages_request(&req);
        let json = serde_json::to_value(&msgs).unwrap();
        assert_eq!(
            json.pointer("/tool_choice"),
            Some(&expected),
            "dptu must thread onto the Tool choice (explicit false included): {json:#}"
        );
    }
}

#[test]
fn mgw_f5_u_red_4_last_tool_carries_the_breakpoint() {
    // U-RED-4 (compile RED pre-cut; FIX-PASS R1 assertion shape): 3 client
    // tools + tool_cache_breakpoint = Last ⇒ the LAST tool carries
    // cache_control ephemeral (ttl-less — the free 4th marker slot), the
    // others None; the gate returns Ok with internal marker_count == 3
    // (tool markers are invisible to the gate) and the request-wide WIRE
    // marker total == 4 (3 message/system + 1 tool) ≤ the API 4-marker cap.
    // Off/None ⇒ all None.
    use crate::request_builder::DraftMessagesRequest;
    use crate::request_validation::RequestValidationError;

    let tools = vec![
        ToolSpec {
            name: "t0".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
        ToolSpec {
            name: "t1".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
        ToolSpec {
            name: "t2".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
    ];
    let items = vec![
        ConversationItem::user("q1"),
        assistant_with_calls(&[("r4_1", "t0")]),
        ConversationItem::tool_result("r4_1", "ok"),
        ConversationItem::system("mid"),
        ConversationItem::user("q2"),
    ];

    // Last: the final tool carries the ttl-less ephemeral marker.
    let mut req = ConversationRequest::from_items(items.clone())
        .with_model("test-model")
        .with_tools(tools.clone());
    req.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
    let msgs = build_messages_request(&req);
    let tool_params = msgs.tools().expect("tools projected");
    let json = serde_json::to_value(&msgs).unwrap();
    assert_eq!(
        json.pointer("/tools/2/cache_control"),
        Some(&serde_json::json!({"type": "ephemeral"})),
        "tools[2] (last) must carry the ttl-less ephemeral marker: {json:#}"
    );
    // MGW F1 (apex-ayl.115): union-forced — the marker field now lives on
    // the Custom variant of the untagged ToolParam union.
    let cc = |tp: &ToolParam| match tp {
        ToolParam::Custom(c) => c.cache_control.is_none(),
        ToolParam::Server(_) => false,
    };
    assert!(cc(&tool_params[0]), "tools[0] stays None");
    assert!(cc(&tool_params[1]), "tools[1] stays None");
    assert!(json.pointer("/tools/0/cache_control").is_none());
    assert!(json.pointer("/tools/1/cache_control").is_none());
    // WIRE marker total == 4 (head + tip + system head + the tool marker);
    // the gate counts only system+message blocks (3) ⇒ Ok.
    let wire = serde_json::to_string(&msgs).unwrap();
    let wire_markers = wire.matches("\"cache_control\"").count();
    assert_eq!(
        wire_markers, 4,
        "wire marker total must be 4 (3 system/message + 1 tool): {wire}"
    );
    DraftMessagesRequest::new(msgs)
        .validate()
        .expect("gate must pass: 3 system+message markers, tool marker invisible to the gate");

    // Off/None control: no tool marker at all (wire total back to 3).
    for bp in [Some(ToolCacheBreakpoint::Off), None] {
        let mut req_off = ConversationRequest::from_items(items.clone())
            .with_model("test-model")
            .with_tools(tools.clone());
        req_off.tool_cache_breakpoint = bp;
        let msgs_off = build_messages_request(&req_off);
        for (i, t) in msgs_off
            .tools()
            .expect("tools projected")
            .iter()
            .enumerate()
        {
            let none_cc = match t {
                ToolParam::Custom(c) => c.cache_control.is_none(),
                ToolParam::Server(_) => false,
            };
            assert!(none_cc, "bp={bp:?}: tools[{i}] must stay None");
        }
        let wire_off = serde_json::to_string(&msgs_off).unwrap();
        assert_eq!(
            wire_off.matches("\"cache_control\"").count(),
            3,
            "bp={bp:?}: wire marker total back to 3: {wire_off}"
        );
        let _ = DraftMessagesRequest::new(msgs_off)
            .validate()
            .expect("gate passes without the tool marker");
    }
}

// ============================================================================
// MGW F1 (apex-ayl.115) — server-tool surface: untagged ToolParam union
// (21 dated GA + BETA mcp_toolset members) + mcp_servers decl surface.
// ============================================================================

use crate::messages::{McpServerDecl, ToolParam, ToolServer, server_tool_from_type};

#[test]
fn mgw_f1_u_red_1_family_default_member_projects() {
    // U-RED-1 (SDD §4): the canonical dated slug at the producer level
    // (config-layer family resolution `web_search → web_search_20250305`
    // is covered at the shell layer, U-RED-4 sibling) projects
    // Server(WebSearch20250305 { name: "web_search", …all-None }); the
    // serialized body carries the landed live grep's needle.
    // PRE-CUT: the union + member do not exist ⇒ compile RED.
    let mut req = messages_test_request(None);
    req.server_tools = Some(vec!["web_search_20250305".to_string()]);
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    let tools = json
        .pointer("/tools")
        .expect("a server-tools-only row must project a tools array");
    let arr = tools.as_array().expect("tools is an array");
    assert_eq!(arr.len(), 1, "exactly the selected member: {json:#}");
    assert_eq!(
        arr[0].get("type").and_then(|t| t.as_str()),
        Some("web_search_20250305"),
        "the canonical dated slug is the wire contract: {json:#}"
    );
    assert_eq!(
        arr[0].get("name").and_then(|n| n.as_str()),
        Some("web_search"),
        "the fixed docs name literal rides with the member: {json:#}"
    );
    // Typed half: the member is the right variant, all knob fields None.
    let params = msgs.tools().expect("tools projected");
    match &params[0] {
        ToolParam::Server(ToolServer::WebSearch20250305 {
            name,
            allowed_callers,
            allowed_domains,
            blocked_domains,
            cache_control,
            defer_loading,
            max_uses,
            strict,
            user_location,
        }) => {
            assert_eq!(name, "web_search");
            assert!(
                allowed_callers.is_none()
                    && allowed_domains.is_none()
                    && blocked_domains.is_none()
                    && cache_control.is_none()
                    && defer_loading.is_none()
                    && max_uses.is_none()
                    && strict.is_none()
                    && user_location.is_none(),
                "all non-required member knobs stay None: {json:#}"
            );
        }
        other => panic!("expected Server(WebSearch20250305), got: {other:?}"),
    }
}

#[test]
fn mgw_f1_u_red_2_variant_table_goldens() {
    // U-RED-2 (SDD §4, 21-variant table + byte-pinned default-form
    // goldens): 20 dated GA slugs via the compile-checked
    // server_tool_from_type map + mcp_toolset constructed directly
    // (its required mcp_server_name is producer-filled; the config
    // layer hard-refuses a bare selection upstream). 18 named members
    // pin the docs name literal; the 3 nameless (browser/computer
    // toolset, mcp_toolset) assert NO name key.
    // PRE-CUT: the union + map do not exist ⇒ compile RED.
    let cases: &[(&str, Option<&str>, serde_json::Value)] = &[
        (
            "bash_20250124",
            Some("bash"),
            serde_json::json!({"type": "bash_20250124", "name": "bash"}),
        ),
        (
            "code_execution_20250522",
            Some("code_execution"),
            serde_json::json!({"type": "code_execution_20250522", "name": "code_execution"}),
        ),
        (
            "code_execution_20250825",
            Some("code_execution"),
            serde_json::json!({"type": "code_execution_20250825", "name": "code_execution"}),
        ),
        (
            "code_execution_20260120",
            Some("code_execution"),
            serde_json::json!({"type": "code_execution_20260120", "name": "code_execution"}),
        ),
        (
            "code_execution_20260521",
            Some("code_execution"),
            serde_json::json!({"type": "code_execution_20260521", "name": "code_execution"}),
        ),
        (
            "browser_toolset_20260801",
            None,
            serde_json::json!({"type": "browser_toolset_20260801"}),
        ),
        (
            "memory_20250818",
            Some("memory"),
            serde_json::json!({"type": "memory_20250818", "name": "memory"}),
        ),
        (
            "computer_toolset_20260801",
            None,
            serde_json::json!({"type": "computer_toolset_20260801"}),
        ),
        (
            "text_editor_20250124",
            Some("str_replace_editor"),
            serde_json::json!({"type": "text_editor_20250124", "name": "str_replace_editor"}),
        ),
        (
            "text_editor_20250429",
            Some("str_replace_based_edit_tool"),
            serde_json::json!({"type": "text_editor_20250429", "name": "str_replace_based_edit_tool"}),
        ),
        (
            "text_editor_20250728",
            Some("str_replace_based_edit_tool"),
            serde_json::json!({"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"}),
        ),
        (
            "web_search_20250305",
            Some("web_search"),
            serde_json::json!({"type": "web_search_20250305", "name": "web_search"}),
        ),
        (
            "web_fetch_20250910",
            Some("web_fetch"),
            serde_json::json!({"type": "web_fetch_20250910", "name": "web_fetch"}),
        ),
        (
            "web_search_20260209",
            Some("web_search"),
            serde_json::json!({"type": "web_search_20260209", "name": "web_search"}),
        ),
        (
            "web_fetch_20260209",
            Some("web_fetch"),
            serde_json::json!({"type": "web_fetch_20260209", "name": "web_fetch"}),
        ),
        (
            "web_fetch_20260309",
            Some("web_fetch"),
            serde_json::json!({"type": "web_fetch_20260309", "name": "web_fetch"}),
        ),
        (
            "web_search_20260318",
            Some("web_search"),
            serde_json::json!({"type": "web_search_20260318", "name": "web_search"}),
        ),
        (
            "web_fetch_20260318",
            Some("web_fetch"),
            serde_json::json!({"type": "web_fetch_20260318", "name": "web_fetch"}),
        ),
        (
            "tool_search_tool_bm25_20251119",
            Some("tool_search_tool_bm25"),
            serde_json::json!({"type": "tool_search_tool_bm25_20251119", "name": "tool_search_tool_bm25"}),
        ),
        (
            "tool_search_tool_regex_20251119",
            Some("tool_search_tool_regex"),
            serde_json::json!({"type": "tool_search_tool_regex_20251119", "name": "tool_search_tool_regex"}),
        ),
    ];
    for (slug, name_literal, golden) in cases {
        let name_literal: Option<&str> = *name_literal;
        let member = server_tool_from_type(slug)
            .unwrap_or_else(|| panic!("server_tool_from_type({slug:?}) must be known"));
        let bytes = serde_json::to_string(&member).unwrap();
        assert_eq!(
            bytes,
            golden.to_string(),
            "byte-pinned default form for {slug:?}"
        );
        let value: serde_json::Value = serde_json::from_str(&bytes).unwrap();
        match name_literal {
            Some(lit) => assert_eq!(
                value.get("name").and_then(|n| n.as_str()),
                Some(lit),
                "{slug:?} must carry the fixed docs name literal"
            ),
            None => assert!(
                value.get("name").is_none(),
                "{slug:?} is a nameless member — NO name key: {bytes}"
            ),
        }
    }
    assert_eq!(
        cases.len(),
        20,
        "20 dated GA slugs (the 21st is mcp_toolset below)"
    );

    // mcp_toolset (BETA): required mcp_server_name (producer-filled), NO
    // name key; default form = {type, mcp_server_name}.
    let mcp = ToolServer::McpToolset {
        mcp_server_name: "search".to_string(),
        cache_control: None,
        configs: None,
        default_config: None,
    };
    let bytes = serde_json::to_string(&mcp).unwrap();
    assert_eq!(
        bytes, r#"{"type":"mcp_toolset","mcp_server_name":"search"}"#,
        "mcp_toolset default form byte pin"
    );
    let value: serde_json::Value = serde_json::from_str(&bytes).unwrap();
    assert!(
        value.get("name").is_none(),
        "mcp_toolset is nameless: {bytes}"
    );
}

#[test]
fn mgw_f1_u_red_3_mcp_servers_and_toolset_pairing() {
    // U-RED-3 (SDD §4): a declared mcp_servers entry + the mcp_toolset
    // member + the pairing name ⇒ the body carries the BETA
    // mcp_servers[0] ({type:"url",…}) AND the tools entry with the
    // producer-filled mcp_server_name. PRE-CUT: compile RED.
    let mut req = messages_test_request(None);
    req.mcp_servers = Some(vec![McpServerDecl {
        name: "search".to_string(),
        url: "https://mcp.example/sse".to_string(),
        authorization_token: None,
        tool_configuration: None,
    }]);
    req.server_tools = Some(vec!["mcp_toolset".to_string()]);
    req.mcp_toolset_server = Some("search".to_string());
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    assert_eq!(
        json.pointer("/mcp_servers/0"),
        Some(&serde_json::json!({
            "type": "url",
            "name": "search",
            "url": "https://mcp.example/sse"
        })),
        "mcp_servers decl maps to the wire param (r#type \"url\"): {json:#}"
    );
    let tools = json
        .pointer("/tools")
        .expect("the mcp_toolset member must project");
    let arr = tools.as_array().expect("tools is an array");
    assert_eq!(
        arr,
        &[serde_json::json!({"type": "mcp_toolset", "mcp_server_name": "search"})],
        "the producer fills mcp_server_name from mcp_toolset_server: {json:#}"
    );
}

#[test]
fn mgw_f1_u_parity_1_default_row_byte_identical() {
    // U-PARITY-1 (green BOTH sides — the byte-parity proof): a default
    // row (no server keys) serializes byte-identically pre/post cut —
    // the untagged Custom variant IS the pre-cut flat struct.
    let tools = vec![
        ToolSpec {
            name: "t0".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
        ToolSpec {
            name: "t1".to_owned(),
            description: Some("d1".to_owned()),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
    ];
    let req = ConversationRequest::from_items(vec![ConversationItem::user("hi")])
        .with_model("test-model")
        .with_tools(tools);
    let json = serde_json::to_value(&build_messages_request(&req)).unwrap();
    assert_eq!(
        json.pointer("/tools"),
        Some(&serde_json::json!([
            {"name": "t0", "input_schema": {"type": "object"}},
            {"name": "t1", "description": "d1", "input_schema": {"type": "object", "properties": {}}}
        ])),
        "client tools stay byte-identical (untagged Custom parity): {json:#}"
    );
    assert!(
        json.get("mcp_servers").is_none(),
        "no mcp_servers key on a default row: {json:#}"
    );
}

#[test]
fn mgw_f1_u_parity_2_client_then_server_order() {
    // U-PARITY-2 (ordering, binding cache-stability rule): 3 client
    // tools + 2 server members ⇒ [c1, c2, c3, s1, s2] — client order
    // preserved, server members appended in config order.
    let tools = vec![
        ToolSpec {
            name: "c1".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
        ToolSpec {
            name: "c2".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
        ToolSpec {
            name: "c3".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
    ];
    let mut req = ConversationRequest::from_items(vec![ConversationItem::user("hi")])
        .with_model("test-model")
        .with_tools(tools);
    req.server_tools = Some(vec![
        "web_fetch_20250910".to_string(),
        "web_search_20250305".to_string(),
    ]);
    let json = serde_json::to_value(&build_messages_request(&req)).unwrap();
    let arr = json
        .pointer("/tools")
        .and_then(|t| t.as_array())
        .expect("5 members projected");
    assert_eq!(arr.len(), 5, "{json:#}");
    assert_eq!(
        arr.iter()
            .map(|t| t.get("name").and_then(|n| n.as_str()))
            .collect::<Vec<_>>(),
        vec![
            Some("c1"),
            Some("c2"),
            Some("c3"),
            Some("web_fetch"),
            Some("web_search"),
        ],
        "client order preserved, server members appended in config order: {json:#}"
    );
    assert_eq!(
        arr[3].get("type").and_then(|t| t.as_str()),
        Some("web_fetch_20250910"),
        "server member 1 keeps its config-order slot: {json:#}"
    );
    assert_eq!(
        arr[4].get("type").and_then(|t| t.as_str()),
        Some("web_search_20250305"),
        "server member 2 keeps its config-order slot: {json:#}"
    );
}

#[test]
fn mgw_f1_u_parity_3_marker_budget_with_server_members() {
    // U-PARITY-3 (marker budget): a Last-breakpoint row + server
    // members ⇒ the F5 marker stays on the LAST CLIENT tool (server
    // members carry no cc by config), request-wide wire marker total
    // ≤ 4, and the gate (system+message count only) passes.
    use crate::request_builder::DraftMessagesRequest;

    let tools = vec![
        ToolSpec {
            name: "t0".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
        ToolSpec {
            name: "t1".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
        ToolSpec {
            name: "t2".to_owned(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            exposure: ToolExposure::default(),

            namespace: None,
        },
    ];
    let items = vec![
        ConversationItem::user("q1"),
        assistant_with_calls(&[("r1_1", "t0")]),
        ConversationItem::tool_result("r1_1", "ok"),
        ConversationItem::system("mid"),
        ConversationItem::user("q2"),
    ];
    let mut req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(tools);
    req.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
    req.server_tools = Some(vec![
        "web_search_20250305".to_string(),
        "web_fetch_20250910".to_string(),
    ]);
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    assert_eq!(
        json.pointer("/tools/2/cache_control"),
        Some(&serde_json::json!({"type": "ephemeral"})),
        "the F5 marker stays on the LAST CLIENT tool: {json:#}"
    );
    assert!(
        json.pointer("/tools/3/cache_control").is_none()
            && json.pointer("/tools/4/cache_control").is_none(),
        "server members carry no marker: {json:#}"
    );
    let wire = serde_json::to_string(&msgs).unwrap();
    assert_eq!(
        wire.matches("\"cache_control\"").count(),
        4,
        "wire marker total stays 4 (3 system/message + 1 tool) ≤ the API cap: {wire}"
    );
    DraftMessagesRequest::new(msgs)
        .validate()
        .expect("gate must pass: tool + server-member markers invisible to the gate");
}

// ============================================================================
// apex-waj.36 cut 1 — D2 Materialise core (SPEC-W2 R-0/R-1/R-5/R-6/R-7).
// Synthetic tests only (hand-built items, inline schemas): the byte-exact
// CC5 gate (13/17/20, the sha256 pins) is N-1's separate bead — no CC5
// filesystem path is hardcoded here.
// ============================================================================

use crate::conversation::tool_search::ToolSearchItem;

/// The row's declared client-carrier for native discovery (G-19): a hand-spelled
/// mirror of `SEARCH_TOOL_NAME`
/// (`xai-grok-tools/src/implementations/search_tool/mod.rs:14`), which is what a
/// registering preset's static region ends up declaring. This crate has no
/// dependency edge to `xai-grok-tools`, so NOTHING checks the two agree — move
/// the registry constant and this file still passes, on a broken name.
/// A BASE tool in the D2 test rows. It was `"ToolSearch"`, a name nothing
/// dispatches (apex-hw0c): declaring it in the fixture is what let the encoder's
/// unreachable in-place arm read as covered.
const D2_CARRIER: &str = "search_tool";

fn d2_tool(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: Some(format!("the {name} tool")),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        exposure: ToolExposure::default(),
        namespace: None,
    }
}

/// A client-executed discovery pair (Responses family): a `tool_search_call`
/// joined to a completed `tool_search_output` by `call_id`, the answer
/// carrying the full definitions (the only quadrant that stores schemas).
fn d2_client_pair(
    call_id: &str,
    tools: Vec<serde_json::Value>,
) -> (ToolSearchItem, ToolSearchItem) {
    let call = tool_search::ToolSearchItem::from_wire(serde_json::json!({
        "id": format!("tsc_{call_id}"),
        "type": "tool_search_call",
        "call_id": call_id,
        "execution": "client",
        "status": "completed",
        "arguments": { "query": "shipping ETA by order ID", "limit": 5 }
    }))
    .expect("the client call decodes");
    let answer = tool_search::ToolSearchItem::client_answer(call_id, tools);
    (call, answer)
}

fn d2_def(name: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "name": name,
        "description": format!("look things up with {name}"),
        "parameters": params
    })
}

/// The top-level `tools[]` names of an encoded request, in wire order.
fn d2_tool_names(msgs: &crate::messages::MessagesRequest) -> Vec<String> {
    serde_json::to_value(msgs)
        .unwrap()
        .pointer("/tools")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.get("name").and_then(serde_json::Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn materialise_tools_equals_base_union_references() {
    // T-1.1: under D2, tools[] = BASE ∪ PROMOTED — one entry per distinct
    // FLAT name promoted by the discovery answers (A-15/A-23).
    let (call, answer) = d2_client_pair(
        "call_m1",
        vec![
            d2_def("lookup_shipping_eta", serde_json::json!({"type": "object"})),
            serde_json::json!({
                "type": "namespace",
                "name": "mcp__codegraph",
                "tools": [
                    d2_def("codegraph_status", serde_json::json!({"type": "object"})),
                    d2_def("codegraph_explore", serde_json::json!({"type": "object"}))
                ]
            }),
        ],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::assistant("on it"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(vec![
            d2_tool(D2_CARRIER),
            d2_tool("base_alpha"),
            d2_tool("base_beta"),
        ]);
    let msgs = build_messages_request(&req);
    let mut names = d2_tool_names(&msgs);
    names.sort();
    let mut expected = vec![
        D2_CARRIER,
        "base_alpha",
        "base_beta",
        "lookup_shipping_eta",
        "mcp__codegraph__codegraph_explore",
        "mcp__codegraph__codegraph_status",
    ];
    expected.sort();
    assert_eq!(
        names, expected,
        "tools[] must be BASE ∪ PROMOTED: {names:?}"
    );
}

#[test]
fn materialise_dedups_by_distinct_name() {
    // T-1.2: two discovery answers promoting one name (two tool_reference
    // blocks across the conversation) → exactly ONE declared entry.
    let (c1, a1) = d2_client_pair(
        "call_d1",
        vec![d2_def(
            "dup_tool",
            serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}}),
        )],
    );
    let (c2, a2) = d2_client_pair(
        "call_d2",
        vec![d2_def(
            "dup_tool",
            serde_json::json!({"type": "object", "properties": {"b": {"type": "string"}}}),
        )],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: c1 },
        ConversationItem::Discovery { item: a1 },
        ConversationItem::Discovery { item: c2 },
        ConversationItem::Discovery { item: a2 },
        ConversationItem::user("next"),
    ];
    let req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(vec![d2_tool(D2_CARRIER), d2_tool("base_a")]);
    let msgs = build_messages_request(&req);
    let names = d2_tool_names(&msgs);
    let dup_count = names.iter().filter(|n| n.as_str() == "dup_tool").count();
    assert_eq!(
        dup_count, 1,
        "the distinct FLAT name is declared exactly once (first-seen wins): {names:?}"
    );
    assert_eq!(names.len(), 3, "BASE(2) + 1 promoted: {names:?}");
}

#[test]
fn promotion_is_append_only() {
    // T-1.4: static tools keep their indices byte-for-byte; the materialised
    // entries sit AFTER the static region (append-only, R-1.3 — the donor's
    // ASCII interleave is deliberately not copied, G-4).
    let (call, answer) = d2_client_pair(
        "call_p1",
        vec![
            d2_def("zz_promo", serde_json::json!({"type": "object"})),
            d2_def("aa_promo", serde_json::json!({"type": "object"})),
        ],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(vec![d2_tool("t0"), d2_tool("t1"), d2_tool("t2")]);
    let msgs = build_messages_request(&req);
    let names = d2_tool_names(&msgs);
    assert_eq!(
        &names[0..3],
        &["t0", "t1", "t2"],
        "the static region is unchanged and in place: {names:?}"
    );
    assert_eq!(
        &names[3..],
        &["aa_promo", "zz_promo"],
        "materialised entries are appended after the static region, ASCII by flat name: {names:?}"
    );
}

#[test]
fn materialised_entry_carries_full_schema() {
    // T-1.5: every materialised entry carries the FULL schema (non-empty,
    // exactly the stored definition) — never a {name}-only stub (R-1.5).
    let full = serde_json::json!({
        "type": "object",
        "properties": { "order_id": { "type": "string" } },
        "required": ["order_id"]
    });
    let (call, answer) =
        d2_client_pair("call_s1", vec![d2_def("lookup_shipping_eta", full.clone())]);
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(vec![d2_tool(D2_CARRIER)]);
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    let entry = json
        .pointer("/tools")
        .and_then(serde_json::Value::as_array)
        .and_then(|t| {
            t.iter().find(|e| {
                e.get("name").and_then(serde_json::Value::as_str) == Some("lookup_shipping_eta")
            })
        })
        .expect("the promoted tool is declared: {json:#}");
    assert_eq!(
        entry.get("input_schema"),
        Some(&full),
        "the materialised entry must carry the full stored schema, not a stub: {entry:#}"
    );
}

#[test]
fn materialised_entry_is_defer_loading_true() {
    // T-1.6: materialised entries mark defer_loading: true (a class marker,
    // never a load-state flag); a NON-deferred static entry emits NO such key
    // (N-4; apex-lk0d: a `Deferred` exposure on an admitted row does —
    // `conversation/messages.rs:1535`, pinned by `lk0d_a`). Every tool here is
    // `d2_tool`-built and that fixture leaves `exposure` at its default
    // (`:4147`), so this surface withholds nothing.
    let (call, answer) = d2_client_pair(
        "call_dl1",
        vec![d2_def("promo", serde_json::json!({"type": "object"}))],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(vec![d2_tool(D2_CARRIER), d2_tool("static_tool")]);
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    let tools = json
        .pointer("/tools")
        .and_then(serde_json::Value::as_array)
        .expect("tools[]");
    for (i, entry) in tools.iter().enumerate() {
        match entry.get("name").and_then(serde_json::Value::as_str) {
            Some("promo") => assert_eq!(
                entry.get("defer_loading"),
                Some(&serde_json::json!(true)),
                "materialised tools[{i}] must carry defer_loading:true: {entry:#}"
            ),
            Some(_) => assert_eq!(
                entry.get("defer_loading"),
                None,
                "a non-deferred static tools[{i}] must emit no defer_loading key \
                 (a `Deferred` exposure on an admitted row does — see `lk0d_a`): {entry:#}"
            ),
            None => panic!("tools[{i}] has no name: {entry:#}"),
        }
    }
}

#[test]
fn pair_survives_adjacency_pass() {
    // T-5.3: the discovery PAIR — assistant tool_use (id echoed) + the
    // adjacent user tool_result whose content is a tool_reference list in
    // select-list order — lands INSIDE clean_orphaned_blocks_by_adjacency
    // and both halves survive it (R-5.1; G-20: a pair split across a message
    // boundary is silently stripped and 400s one turn later).
    let (call, answer) = d2_client_pair(
        "call_x53",
        vec![
            d2_def("lookup_shipping_eta", serde_json::json!({"type": "object"})),
            d2_def("track_parcel", serde_json::json!({"type": "object"})),
        ],
    );
    let items = vec![
        ConversationItem::user("q"),
        ConversationItem::assistant("searching"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
    ];
    let req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(vec![d2_tool(D2_CARRIER)]);
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    let messages = json
        .pointer("/messages")
        .and_then(serde_json::Value::as_array)
        .expect("messages[]");
    // Locate the tool_use half: an assistant message carrying it.
    let (use_idx, use_block) = messages
        .iter()
        .enumerate()
        .find_map(|(i, m)| {
            if m.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
                return None;
            }
            let blocks = m.get("content").and_then(serde_json::Value::as_array)?;
            let b = blocks
                .iter()
                .find(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_use"))?;
            Some((i, b))
        })
        .expect("the call half must reach the wire as a tool_use block: {json:#}");
    assert_eq!(
        use_block.get("name").and_then(serde_json::Value::as_str),
        Some(D2_CARRIER),
        "the tool_use names the declared discovery carrier: {use_block:#}"
    );
    // The tool_result half: the NEXT message, a user role, tool_use_id
    // echoed, content a tool_reference list in select-list order.
    let result_message = messages
        .get(use_idx + 1)
        .filter(|m| m.get("role").and_then(serde_json::Value::as_str) == Some("user"))
        .expect("the answer half must be the adjacent user message: {json:#}");
    let blocks = result_message
        .get("content")
        .and_then(serde_json::Value::as_array)
        .expect("block content");
    let result_block = blocks
        .iter()
        .find(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_result"))
        .expect("the tool_result survives the adjacency pass: {result_message:#}");
    let refs = result_block
        .get("content")
        .and_then(serde_json::Value::as_array)
        .expect("tool_result content is a block array");
    let names: Vec<&str> = refs
        .iter()
        .filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_reference"))
        .filter_map(|b| b.get("tool_name").and_then(serde_json::Value::as_str))
        .collect();
    assert_eq!(
        names,
        vec!["lookup_shipping_eta", "track_parcel"],
        "the reference list is FLAT, in select-list order (A-16): {result_block:#}"
    );
}

#[test]
fn tool_use_id_echoed_exactly() {
    // T-5.4: the answer half's tool_use_id equals the call half's id,
    // byte-for-byte (`call_*` on the Responses family, `srvtoolu_*` on the
    // Messages family) — the adjacency pass matches on exactly this.
    let (call, answer) = d2_client_pair(
        "call_echo_9x",
        vec![d2_def(
            "lookup_shipping_eta",
            serde_json::json!({"type": "object"}),
        )],
    );
    let items = vec![
        ConversationItem::user("q"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
    ];
    let req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(vec![d2_tool(D2_CARRIER)]);
    let msgs = build_messages_request(&req);
    let json = serde_json::to_value(&msgs).unwrap();
    let messages = json
        .pointer("/messages")
        .and_then(serde_json::Value::as_array)
        .unwrap();
    let use_id = messages
        .iter()
        .find_map(|m| {
            if m.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
                return None;
            }
            m.get("content")
                .and_then(serde_json::Value::as_array)?
                .iter()
                .find(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_use"))?
                .get("id")
                .cloned()
        })
        .expect("the tool_use id: {json:#}");
    let result_id = messages
        .iter()
        .find_map(|m| {
            if m.get("role").and_then(serde_json::Value::as_str) != Some("user") {
                return None;
            }
            m.get("content")
                .and_then(serde_json::Value::as_array)?
                .iter()
                .find(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_result"))?
                .get("tool_use_id")
                .cloned()
        })
        .expect("the tool_result tool_use_id: {json:#}");
    assert_eq!(
        use_id, result_id,
        "the id echo must be byte-for-byte: use={use_id:?} result={result_id:?}"
    );
    assert_eq!(
        use_id,
        serde_json::json!("call_echo_9x"),
        "the echoed id is the pair's join key: {use_id:?}"
    );
}

#[test]
fn no_cache_control_under_tools() {
    // T-6.1: the knob Off (and None) ⇒ ZERO cache_control under tools[] —
    // the materialised entries included (R-6: budget ≤ 4 total, ≤ 3 when
    // off; the tool marker spends the free 4th slot only when Last).
    for bp in [Some(ToolCacheBreakpoint::Off), None] {
        let (call, answer) = d2_client_pair(
            "call_cc1",
            vec![d2_def("promo", serde_json::json!({"type": "object"}))],
        );
        let items = vec![
            ConversationItem::user("hi"),
            ConversationItem::Discovery { item: call },
            ConversationItem::Discovery { item: answer },
            ConversationItem::user("next"),
        ];
        let mut req = ConversationRequest::from_items(items)
            .with_model("test-model")
            .with_tools(vec![d2_tool(D2_CARRIER), d2_tool("static_tool")]);
        req.tool_cache_breakpoint = bp;
        let msgs = build_messages_request(&req);
        let json = serde_json::to_value(&msgs).unwrap();
        let tools = json
            .pointer("/tools")
            .and_then(serde_json::Value::as_array)
            .expect("tools[]");
        assert!(!tools.is_empty(), "tools[] projected: {json:#}");
        for (i, entry) in tools.iter().enumerate() {
            assert_eq!(
                entry.get("cache_control"),
                None,
                "bp={bp:?}: tools[{i}] must carry no cache_control: {entry:#}"
            );
        }
    }
}

#[test]
fn tools_breakpoint_index_is_promotion_invariant() {
    // T-6.2: with Last + Materialise, the marked index and the bytes of
    // tools[0..=marked] are IDENTICAL before and after a promotion (R-6.2
    // pin preferred over refuse). The money mutant — marking mapped[len-1]
    // AFTER the materialised append — moves the marker onto a materialised
    // entry on every promotion (a silent, billed cache write of the whole
    // tools block) and fails this test.
    let static_tools = vec![d2_tool("t0"), d2_tool("t1"), d2_tool("t2")];

    let before: serde_json::Value = {
        let mut req = ConversationRequest::from_items(vec![ConversationItem::user("hi")])
            .with_model("test-model")
            .with_tools(static_tools.clone());
        req.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
        serde_json::to_value(&build_messages_request(&req)).unwrap()
    };
    let (call, answer) = d2_client_pair(
        "call_bp1",
        vec![
            d2_def("promo_a", serde_json::json!({"type": "object"})),
            d2_def("promo_b", serde_json::json!({"type": "object"})),
        ],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let mut req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(static_tools);
    req.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
    let after = serde_json::to_value(&build_messages_request(&req)).unwrap();

    let tools_of = |v: &serde_json::Value| -> Vec<serde_json::Value> {
        v.pointer("/tools")
            .and_then(serde_json::Value::as_array)
            .expect("tools[]")
            .clone()
    };
    let (before_tools, after_tools) = (tools_of(&before), tools_of(&after));
    let marked_of = |tools: &[serde_json::Value]| {
        tools
            .iter()
            .position(|t| t.get("cache_control").is_some())
            .expect("exactly one marked tool: {tools:#?}")
    };
    let (marked_before, marked_after) = (marked_of(&before_tools), marked_of(&after_tools));
    assert_eq!(
        marked_before, marked_after,
        "the marked index must not move on a promotion: before={marked_before} after={marked_after} \
         (before: {before_tools:#?} after: {after_tools:#?})"
    );
    assert_eq!(
        marked_before, 2,
        "the marker stays on the LAST STATIC client tool: {after_tools:#?}"
    );
    assert_eq!(
        &before_tools[0..=marked_before],
        &after_tools[0..=marked_after],
        "the cached prefix tools[0..=marked] must be byte-identical across a promotion"
    );
    assert_eq!(
        after_tools.len(),
        before_tools.len() + 2,
        "the promotion appends exactly the promoted entries: {after_tools:#?}"
    );
}

#[test]
fn placeholder_index_stable() {
    // T-7.2: the DeferredToolPlaceholder sits at a FIXED index — the first
    // slot after the static region — identical before and after a promotion
    // (R-7.2; the mutant is the donor's floating len-2 rule, which moves it).
    // Emitted verbatim: donor parity, NOT a provider requirement (R-7.4).
    let static_tools = vec![d2_tool("t0"), d2_tool("t1"), d2_tool("t2")];
    let expected_placeholder = serde_json::json!({
        "name": "DeferredToolPlaceholder",
        "description": "Reserved placeholder that keeps deferred tool loading active; never call this tool.",
        "input_schema": { "type": "object", "properties": {} },
        "defer_loading": true
    });

    let armed = |items: Vec<ConversationItem>, tools: Vec<ToolSpec>| {
        let mut req = ConversationRequest::from_items(items)
            .with_model("test-model")
            .with_tools(tools);
        req.search_admission = Some(SearchAdmission::for_row(true, &req.tools));
        req
    };

    let before_tools: Vec<serde_json::Value> = {
        let req = armed(vec![ConversationItem::user("hi")], static_tools.clone());
        let json = serde_json::to_value(&build_messages_request(&req)).unwrap();
        json.pointer("/tools")
            .and_then(serde_json::Value::as_array)
            .unwrap()
            .clone()
    };
    let (call, answer) = d2_client_pair(
        "call_ph1",
        vec![d2_def("promo", serde_json::json!({"type": "object"}))],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let req = armed(items, static_tools);
    let json = serde_json::to_value(&build_messages_request(&req)).unwrap();
    let after_tools: Vec<serde_json::Value> = json
        .pointer("/tools")
        .and_then(serde_json::Value::as_array)
        .unwrap()
        .clone();

    // Unarmed control: no placeholder at all.
    let unarmed = ConversationRequest::from_items(vec![ConversationItem::user("hi")])
        .with_model("test-model")
        .with_tools(vec![d2_tool("t0")]);
    let unarmed_json = serde_json::to_value(&build_messages_request(&unarmed)).unwrap();
    let unarmed_tools = unarmed_json
        .pointer("/tools")
        .and_then(serde_json::Value::as_array)
        .unwrap();
    assert!(
        unarmed_tools
            .iter()
            .all(|t| t.get("name").and_then(serde_json::Value::as_str)
                != Some("DeferredToolPlaceholder")),
        "no placeholder on an unadmitted row: {unarmed_json:#}"
    );

    let index_of = |tools: &[serde_json::Value]| {
        tools
            .iter()
            .position(|t| {
                t.get("name").and_then(serde_json::Value::as_str) == Some("DeferredToolPlaceholder")
            })
            .expect("the admitted row carries the placeholder: {tools:#?}")
    };
    let (before_idx, after_idx) = (index_of(&before_tools), index_of(&after_tools));
    assert_eq!(
        before_idx, after_idx,
        "the placeholder index must be promotion-invariant (the donor len-2 rule moves it): \
         before={before_idx} after={after_idx}"
    );
    assert_eq!(
        before_idx, 3,
        "the fixed index is the first slot after the static region: {before_tools:#?}"
    );
    assert_eq!(
        before_tools[before_idx], expected_placeholder,
        "the placeholder is emitted verbatim: {:#}",
        before_tools[before_idx]
    );
    assert_eq!(
        after_tools[after_idx], expected_placeholder,
        "the placeholder is emitted verbatim after a promotion: {:#}",
        after_tools[after_idx]
    );
    assert_eq!(
        after_tools.len(),
        before_tools.len() + 1,
        "the promotion appends exactly one materialised entry after the placeholder: {after_tools:#?}"
    );
}

// ============================================================================
// apex-waj.36 cut 2 — D2 advertisement (R-2) + ToolSearch max_results
// declaration (R-3) + select-list-order replay (R-4). Synthetic tests only:
// the byte-exact CC5 gate (the 2,728 / 53462a528780 advertisement and the
// 953 / 055d548fb923 entry pins) is N-1's separate bead — no CC5 filesystem
// path is hardcoded here. The select: query PARSING (R-4.1..R-4.5) is the
// hosted ToolSearch (provider-side); the encoder only replays.
// ============================================================================

/// T-2.1's independent oracle: the fixed advertisement sentence, byte-
/// identical to the donor (the U+2014 em-dash spelled explicitly — an
/// ASCII `-` in the encoder OR here is the T-2.1 mutant) and the literal
/// `select:` grammar text. The carrier slot carries the registry name the
/// row declares (D2_CARRIER); apex-hw0c killed the encoder's hardcoded
/// `ToolSearch` there, and `advertisement_names_a_declared_tool` checks the
/// sentence against the encoded tools[] rather than against this oracle.
const D2_AD_SENTENCE: &str = "The following deferred tools are now available via search_tool. Their schemas are NOT loaded \u{2014} calling them directly will fail with InputValidationError. Use search_tool with query \"select:<name>[,<name>...]\" to load tool schemas before calling them:";

/// An admitted D2 row: `supports_search_tool` on, surface non-empty.
fn d2_armed_req(items: Vec<ConversationItem>, tools: Vec<ToolSpec>) -> ConversationRequest {
    let mut req = ConversationRequest::from_items(items)
        .with_model("test-model")
        .with_tools(tools);
    req.search_admission = Some(SearchAdmission::for_row(true, &req.tools));
    req
}

/// The encoded `system` texts of a request — the block array when the
/// encoder emits Blocks (marked or multi-block), the single string when it
/// collapses to Text.
fn d2_system_texts(msgs: &crate::messages::MessagesRequest) -> Vec<String> {
    let json = serde_json::to_value(msgs).unwrap();
    match json.get("system") {
        None => Vec::new(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                b.get("text")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect(),
        Some(other) => panic!("unexpected system shape: {other:#}"),
    }
}

/// The advertisement fragment of an encoded request (the system text
/// opening with the fixed sentence), or None.
fn d2_advertisement(msgs: &crate::messages::MessagesRequest) -> Option<String> {
    d2_system_texts(msgs)
        .into_iter()
        .find(|t| t.starts_with("The following deferred tools"))
}

/// The `tool_name`s of the replayed discovery `tool_result`'s
/// `tool_reference` blocks, in wire order (the select-list order, R-4.6).
fn d2_replayed_reference_names(msgs: &crate::messages::MessagesRequest) -> Vec<String> {
    let json = serde_json::to_value(msgs).unwrap();
    let messages = json
        .pointer("/messages")
        .and_then(serde_json::Value::as_array)
        .expect("messages[]");
    let result_block = messages
        .iter()
        .filter_map(|m| m.get("content").and_then(serde_json::Value::as_array))
        .flatten()
        .find(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_result"))
        .expect("the replayed tool_result: {json:#}");
    result_block
        .get("content")
        .and_then(serde_json::Value::as_array)
        .expect("tool_result content is a block array")
        .iter()
        .filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_reference"))
        .filter_map(|b| {
            b.get("tool_name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// A client-executed discovery pair with an explicit `select:` query and
/// the `max_results` spelling (R-3.1: `max_results` is the Messages
/// spelling — the call half carries what the model sent, verbatim, R-5.1).
/// The answer stores exactly the tools the provider resolved (misses are
/// already dropped there — R-4.7).
fn d2_client_pair_select(
    call_id: &str,
    query: &str,
    tools: Vec<serde_json::Value>,
) -> (ToolSearchItem, ToolSearchItem) {
    let call = tool_search::ToolSearchItem::from_wire(serde_json::json!({
        "id": format!("tsc_{call_id}"),
        "type": "tool_search_call",
        "call_id": call_id,
        "execution": "client",
        "status": "completed",
        "arguments": { "query": query, "max_results": 5 }
    }))
    .expect("the client call decodes");
    let answer = tool_search::ToolSearchItem::client_answer(call_id, tools);
    (call, answer)
}

#[test]
fn advertisement_fragment_structure() {
    // T-2.1: the fragment is the fixed sentence VERBATIM (the U+2014
    // em-dash present — an ASCII `-` is the mutant), one `\n`, the
    // deferred names one per line ASCII-sorted, and NO trailing newline
    // inside the fragment. (The CC5 byte pin — 2,728 chars /
    // sha256[:12] = 53462a528780 — is N-1's; the STRUCTURE is pinned here.)
    let (call, answer) = d2_client_pair(
        "call_ad1",
        vec![
            d2_def("zeta_tool", serde_json::json!({"type": "object"})),
            d2_def("alpha_tool", serde_json::json!({"type": "object"})),
            d2_def("beta_tool", serde_json::json!({"type": "object"})),
        ],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    // apex-hw0c fix-1: the ad only rides a request whose own static region
    // declares the carrier, so the fixture declares it as production does.
    let msgs = build_messages_request(&d2_armed_req(
        items,
        vec![d2_tool("base_tool"), d2_tool(D2_CARRIER)],
    ));
    let fragment = d2_advertisement(&msgs)
        .unwrap_or_else(|| panic!("the admitted row advertises its deferred set: {msgs:?}"));
    let expected = format!("{D2_AD_SENTENCE}\nalpha_tool\nbeta_tool\nzeta_tool");
    assert_eq!(
        fragment, expected,
        "the fragment is the sentence + one \\n + the names one per line ASCII-sorted"
    );
    assert!(
        fragment.contains('\u{2014}'),
        "the U+2014 em-dash must survive verbatim: {fragment:?}"
    );
    assert!(
        !fragment.ends_with('\n'),
        "no trailing newline inside the fragment: {fragment:?}"
    );
}

#[test]
fn advertisement_invariant_under_promotion() {
    // T-2.2 (THE headline mutant): the advertisement is computed ONCE from
    // the row's deferred set — a promoted name does NOT leave it. The
    // mutant recomputes the list as `deferred − promoted` (the obvious
    // wrong implementation); here every deferred name IS promoted — in
    // this model discovery loads materialise, and the replayed answer pair
    // stays in history — so the mutant emits an EMPTY name list and the
    // fragment collapses to the bare sentence. The crate carries no sha2
    // (Cargo.toml is outside this cut's PATHSPEC), so byte-equality is
    // asserted — it implies the sha256 identity the spec names.
    let (call, answer) = d2_client_pair(
        "call_ad2",
        vec![
            d2_def("zeta_tool", serde_json::json!({"type": "object"})),
            d2_def("alpha_tool", serde_json::json!({"type": "object"})),
        ],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call.clone() },
        ConversationItem::Discovery {
            item: answer.clone(),
        },
        ConversationItem::user("next"),
    ];
    // The turn the promotion lands on. The carrier rides the fixture's own
    // static region (apex-hw0c fix-1: no carrier declared ⇒ no ad to compare).
    let at_promotion = build_messages_request(&d2_armed_req(
        items.clone(),
        vec![d2_tool("base_tool"), d2_tool(D2_CARRIER)],
    ));
    // A later turn: the promoted names are long since in tools[] — the
    // advertisement must be byte-identical (the names did not leave it).
    let items_later = vec![
        items,
        vec![
            ConversationItem::assistant("done"),
            ConversationItem::user("and another"),
        ],
    ]
    .into_iter()
    .flatten()
    .collect();
    let later = build_messages_request(&d2_armed_req(
        items_later,
        vec![d2_tool("base_tool"), d2_tool(D2_CARRIER)],
    ));
    let expected = format!("{D2_AD_SENTENCE}\nalpha_tool\nzeta_tool");
    let at_fragment =
        d2_advertisement(&at_promotion).expect("the row advertises at the promotion turn");
    let later_fragment =
        d2_advertisement(&later).expect("the row still advertises on a later turn");
    assert_eq!(
        at_fragment, expected,
        "every loaded (promoted) name stays in the advertisement"
    );
    assert_eq!(
        at_fragment, later_fragment,
        "the advertisement is promotion-invariant: sha256-identical (byte-identical) \
         before and after the names sit in tools[]"
    );
    // The names ARE promoted — in tools[] — which is what the invariant is about.
    let later_names = d2_tool_names(&later);
    assert!(
        later_names.contains(&"alpha_tool".to_owned())
            && later_names.contains(&"zeta_tool".to_owned()),
        "the advertised names are the materialised ones: {later_names:?}"
    );
}

#[test]
fn advertisement_disjoint_from_static_tools() {
    // T-2.3: advertisement_names ∩ static_tool_names == {} — the search
    // surface (D2_CARRIER), the placeholder, and any statically-loaded
    // tool are excluded. Mutant: include the search surface in the
    // deferred list.
    let (call, answer) = d2_client_pair(
        "call_ad3",
        vec![
            d2_def("shared_tool", serde_json::json!({"type": "object"})),
            d2_def("only_loaded", serde_json::json!({"type": "object"})),
        ],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    // The search surface is in the static region exactly as a registering
    // preset delivers it (apex-hw0c fix-1: without a declared carrier there is
    // no advertisement to take apart).
    let static_tools = vec![
        d2_tool(D2_CARRIER),
        d2_tool("shared_tool"),
        d2_tool("static_only"),
    ];
    let msgs = build_messages_request(&d2_armed_req(items, static_tools.clone()));
    let fragment = d2_advertisement(&msgs).expect("the admitted row advertises its deferred set");
    let names: Vec<&str> = fragment
        .split('\n')
        .skip(1)
        .filter(|line| !line.is_empty())
        .collect();
    let static_names: Vec<&str> = static_tools.iter().map(|t| t.name.as_str()).collect();
    for name in &names {
        assert!(
            !static_names.contains(name),
            "static tool {name:?} must not be advertised"
        );
        assert!(
            !name.eq_ignore_ascii_case(D2_CARRIER) && *name != "DeferredToolPlaceholder",
            "the search surface / placeholder must not be advertised: {name:?}"
        );
    }
    assert_eq!(
        names,
        vec!["only_loaded"],
        "the shared name keeps its STATIC entry (excluded from the ad); \
         the loaded-only name is advertised: {fragment:?}"
    );
}

#[test]
fn no_system_role_message_emitted() {
    // T-2.4 (R-2.4/R-2.5): the advertisement rides a `system[]` text
    // block, NOT a `role:"system"` message — `MessageRole` has only
    // User/Assistant. Mutant: add a System variant and emit the ad as a
    // message (which would also land between a tool_use and its
    // tool_result and be silently stripped by the adjacency cleanup,
    // G-20 — exactly the failure a message-form ad invites).
    let (call, answer) = d2_client_pair(
        "call_ad4",
        vec![d2_def("promo", serde_json::json!({"type": "object"}))],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let msgs = build_messages_request(&d2_armed_req(
        items,
        vec![d2_tool("base_tool"), d2_tool(D2_CARRIER)],
    ));
    // The negative must not be vacuous: the ad did arrive (via system[]).
    assert!(
        d2_advertisement(&msgs).is_some(),
        "the advertisement is present as a system[] block: {msgs:?}"
    );
    let json = serde_json::to_value(&msgs).unwrap();
    let messages = json
        .pointer("/messages")
        .and_then(serde_json::Value::as_array)
        .expect("messages[]");
    for (i, m) in messages.iter().enumerate() {
        assert!(
            matches!(
                m.get("role").and_then(serde_json::Value::as_str),
                Some("user") | Some("assistant")
            ),
            "messages[{i}] has a non User/Assistant role — the ad must not \
             be a role:\"system\" message: {m:#}"
        );
    }
}

#[test]
fn advertisement_inside_cached_prefix() {
    // T-2.6: the advertisement block's index is < (or ==) the index of
    // the marked last system block — the ad sits INSIDE the cached
    // prefix. Mutant: move it after the marked block (a per-turn cache
    // bust of the whole system param).
    let (call, answer) = d2_client_pair(
        "call_ad6",
        vec![d2_def("promo", serde_json::json!({"type": "object"}))],
    );
    let items = vec![
        ConversationItem::system("stable instructions"),
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
        ConversationItem::system("turn-variable context"),
    ];
    let msgs = build_messages_request(&d2_armed_req(
        items,
        vec![d2_tool("base_tool"), d2_tool(D2_CARRIER)],
    ));
    let json = serde_json::to_value(&msgs).unwrap();
    let system = json
        .get("system")
        .and_then(serde_json::Value::as_array)
        .expect("the multi-block system param is an array: {json:#}");
    let ad_idx = system
        .iter()
        .position(|b| {
            b.get("text")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|t| t.starts_with("The following deferred tools"))
        })
        .expect("the advertisement block is present: {system:#?}");
    let marked_idx = system
        .iter()
        .position(|b| b.get("cache_control").is_some())
        .expect("the last system block carries the marker: {system:#?}");
    assert!(
        ad_idx <= marked_idx,
        "the advertisement must sit at or before the marked (last) system \
         block — inside the cached prefix: ad={ad_idx} marked={marked_idx} {system:#?}"
    );
}

#[test]
fn toolsearch_schema_matches_donor() {
    // T-3.1: sorted(required) == ["max_results", "query"], max_results
    // default 5 and type number, additionalProperties false. Mutant: drop
    // max_results from required (the intel's shape, C-3). The 953-char
    // donor description (the three query forms, G-10) is pinned here at
    // the structural level; the byte pin (953 / 055d548fb923) is N-1's.
    // apex-hw0c fix-1: the declaration is the caller's own entry canonicalised in
    // place, so the fixture declares the carrier as a registering preset does.
    let msgs = build_messages_request(&d2_armed_req(
        vec![ConversationItem::user("hi")],
        vec![d2_tool(D2_CARRIER), d2_tool("static_tool")],
    ));
    let json = serde_json::to_value(&msgs).unwrap();
    let entry = json
        .pointer("/tools")
        .and_then(serde_json::Value::as_array)
        .and_then(|t| {
            t.iter()
                .find(|e| e.get("name").and_then(serde_json::Value::as_str) == Some(D2_CARRIER))
        })
        .unwrap_or_else(|| panic!("the admitted row declares the search carrier: {json:#}"));
    let schema = entry
        .get("input_schema")
        .expect("the declaration carries input_schema");
    let required = schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .expect("required[]")
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    let mut sorted_required = required.clone();
    sorted_required.sort();
    assert_eq!(
        sorted_required,
        vec!["max_results", "query"],
        "BOTH query and max_results are required (the intel's shape is \
         required==[query] — C-3): {required:?}"
    );
    let max_results = &schema["properties"]["max_results"];
    assert_eq!(
        max_results.get("default"),
        Some(&serde_json::json!(5)),
        "max_results defaults to 5: {max_results:#}"
    );
    assert_eq!(
        max_results.get("type"),
        Some(&serde_json::json!("number")),
        "max_results is a number: {max_results:#}"
    );
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&serde_json::json!(false)),
        "additionalProperties is false: {schema:#}"
    );
    assert_eq!(
        schema["properties"]["query"]["type"],
        serde_json::json!("string"),
        "query is a string"
    );
    // Key order is the donor's (G-8; the crate's preserve_order keeps it
    // on the wire).
    let keys = |v: &serde_json::Value| -> Vec<String> {
        v.as_object().expect("object").keys().cloned().collect()
    };
    assert_eq!(
        keys(schema),
        vec![
            "$schema",
            "type",
            "properties",
            "required",
            "additionalProperties"
        ]
    );
    assert_eq!(keys(&schema["properties"]), vec!["query", "max_results"]);
    assert_eq!(
        keys(&schema["properties"]["query"]),
        vec!["description", "type"]
    );
    assert_eq!(
        keys(&schema["properties"]["max_results"]),
        vec!["description", "default", "type"]
    );
    // The 953-char donor description (G-9): the only place the model is
    // told the `select:` grammar exists (G-10's three query forms).
    let description = entry
        .get("description")
        .and_then(serde_json::Value::as_str)
        .expect("the declaration carries the donor description");
    assert_eq!(
        description.chars().count(),
        953,
        "the donor description is 953 chars (the byte pin 055d548fb923 is N-1's)"
    );
    assert!(
        description.contains("select:Read,Edit,Grep")
            && description.contains("notebook jupyter")
            && description.contains("+slack send"),
        "the three query forms (G-10) are present: {description:?}"
    );
    // A live declared tool: no defer_loading key (the donor entry has
    // none — the materialised class marker is not copied onto it). This row
    // DOES admit (`d2_armed_req`:4714), so the key is absent because the
    // carrier is not `Deferred`, not because it is static:
    // `conversation/messages.rs:1535` is what marks a withheld static entry on
    // an admitted row, and this carrier is not withheld.
    assert_eq!(
        entry.get("defer_loading"),
        None,
        "the search carrier is a live declared tool, not a materialised entry: {entry:#}"
    );
}

#[test]
fn toolsearch_schema_has_no_limit_key() {
    // T-3.2 (R-3.3): the Messages carrier schema MUST NOT emit a
    // `limit` key — that is the Responses spelling (optional, default 8).
    // Mutant: emit the Responses `limit` spelling. And `max_results` is
    // REQUIRED (the Responses `limit` is optional).
    let msgs = build_messages_request(&d2_armed_req(
        vec![ConversationItem::user("hi")],
        vec![d2_tool(D2_CARRIER), d2_tool("static_tool")],
    ));
    let json = serde_json::to_value(&msgs).unwrap();
    let schema = json
        .pointer("/tools")
        .and_then(serde_json::Value::as_array)
        .and_then(|t| {
            t.iter()
                .find(|e| e.get("name").and_then(serde_json::Value::as_str) == Some(D2_CARRIER))
        })
        .unwrap_or_else(|| panic!("the admitted row declares the search carrier: {json:#}"))
        .get("input_schema")
        .expect("input_schema");
    assert!(
        schema["properties"].get("limit").is_none(),
        "no `limit` key in the Messages schema (the Responses spelling \
         must not cross — R-3.3): {schema:#}"
    );
    let required = schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .expect("required[]")
        .iter()
        .any(|v| v == &serde_json::json!("max_results"));
    assert!(
        required,
        "max_results is REQUIRED (the Responses limit is optional): {schema:#}"
    );
}

#[test]
fn select_result_in_list_order_not_ascii() {
    // T-4.5 (R-4.6): the replayed tool_result's tool_reference blocks are
    // in SELECT-LIST order — NOT ASCII (the ASCII sort is the tools[]
    // order, G-4; applying it to the reference list is the T-4.5 mutant).
    // Verifies Cut 1's transcript.
    let (call, answer) = d2_client_pair_select(
        "call_so1",
        "select:zeta_tool,alpha_tool",
        vec![
            d2_def("zeta_tool", serde_json::json!({"type": "object"})),
            d2_def("alpha_tool", serde_json::json!({"type": "object"})),
        ],
    );
    let items = vec![
        ConversationItem::user("q"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    // The carrier must be declared by the caller for the discovery pair to
    // replay as a tool_use/tool_result at all (apex-hw0c fix-1).
    let msgs = build_messages_request(&d2_armed_req(
        items,
        vec![d2_tool(D2_CARRIER), d2_tool("static_tool")],
    ));
    let refs = d2_replayed_reference_names(&msgs);
    assert_eq!(
        refs,
        vec!["zeta_tool", "alpha_tool"],
        "the reference list replays the SELECT-LIST order, not the ASCII \
         sort: {refs:?}"
    );
    // The two orders genuinely diverge: tools[] IS ASCII-sorted (R-1.3) —
    // the materialised tail keeps that sort while the references do not.
    let tool_names = d2_tool_names(&msgs);
    let materialised: Vec<&str> = tool_names
        .iter()
        .map(String::as_str)
        .filter(|n| *n == "zeta_tool" || *n == "alpha_tool")
        .collect();
    assert_eq!(
        materialised,
        vec!["alpha_tool", "zeta_tool"],
        "tools[] keeps the ASCII order (the reference list's sort is the \
         tools[] order — G-4 — and is wrong there): {tool_names:?}"
    );
    // The call half carries the select: query verbatim (R-5.1).
    let json = serde_json::to_value(&msgs).unwrap();
    let call_input = json
        .pointer("/messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|messages| {
            messages
                .iter()
                .filter_map(|m| m.get("content").and_then(serde_json::Value::as_array))
                .flatten()
                .find(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_use"))
        })
        .expect("the replayed tool_use: {json:#}")
        .get("input")
        .cloned()
        .expect("the tool_use input");
    assert_eq!(
        call_input.get("query"),
        Some(&serde_json::json!("select:zeta_tool,alpha_tool")),
        "the select: query is replayed verbatim: {call_input:#}"
    );
}

#[test]
fn select_partial_drops_misses() {
    // T-4.6 (R-4.7): partial results are in-band — the provider's answer
    // stores only the resolvable names, and the encoder replays exactly
    // that: unresolvable names are DROPPED from the tool_reference list,
    // never turned into a synthetic reference (a tool_reference to an
    // undeclared name is the proven G-16 400 — H-11 would fire). Mutant:
    // emit a tool_reference for the miss.
    let (call, answer) = d2_client_pair_select(
        "call_so2",
        "select:real_tool,bogus_tool",
        // The provider resolved only real_tool; bogus_tool is absent from
        // the answer (R-4.7 — the miss never reaches the encoder as a
        // reference, it is simply not in the stored list).
        vec![d2_def("real_tool", serde_json::json!({"type": "object"}))],
    );
    let items = vec![
        ConversationItem::user("q"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    // Same carrier precondition as the select-order test above: no declared
    // carrier ⇒ no replayed pair to inspect (apex-hw0c fix-1).
    let msgs = build_messages_request(&d2_armed_req(
        items,
        vec![d2_tool(D2_CARRIER), d2_tool("static_tool")],
    ));
    let refs = d2_replayed_reference_names(&msgs);
    assert_eq!(
        refs,
        vec!["real_tool"],
        "only the resolvable name is replayed — the miss is not turned \
         into a synthetic tool_reference: {refs:?}"
    );
    // And the replayed reference resolves in tools[]: H-11 does not fire.
    let json = serde_json::to_value(&msgs).unwrap();
    let violations = crate::conversation::outbound_lint::lint_outbound_request(
        crate::conversation::projection::Boundary::Vertex,
        &json,
    );
    assert!(
        violations.iter().all(|v| v.rule != "H-11"),
        "every replayed tool_reference resolves in tools[] — H-11 is clean: \
         {violations:?}"
    );
}

// ============================================================================
// apex-hw0c (TOOLSEARCH-NAME-1) — the carrier NAME the encoder declares must
// RESOLVE. Cut 2 pinned the declaration's bytes and never asked whether any
// dispatcher could answer it, so the admitted claude row shipped an uncalled
// tool (live: "Failed to parse arguments for tool `ToolSearch`: Tool not found:
// ToolSearch", 7x per turn — capture 2026-10-07T194238Z).
//
// The dispatch derivation (the registry's `client_name` lookup, the not-found
// path, the shell mapping that builds a production static region) is stated once
// on `TOOL_SEARCH_CARRIER_NAME` in messages.rs and is not re-cited here. What a
// test in THIS crate can pin is the encoder's own half: it may name only tools
// the caller's static region declared. A fixture that means to exercise the
// carrier spells the registry name by hand (`d2_tool(D2_CARRIER)`) — a literal
// mirror, not the registry, which this crate has no dependency edge to (see the
// const's doc). A fixture WITHOUT it is the carrier-absent case below: the
// encoder must then name the carrier nowhere in the request.
// ============================================================================
use std::collections::BTreeSet;

/// The `name` of every `tool_use` block an encoded request emits, in wire
/// order — i.e. the calls a dispatcher will be asked to resolve.
fn d2_replayed_tool_use_names(msgs: &crate::messages::MessagesRequest) -> Vec<String> {
    serde_json::to_value(msgs)
        .unwrap()
        .pointer("/messages")
        .and_then(serde_json::Value::as_array)
        .expect("messages[]")
        .iter()
        .filter_map(|m| m.get("content").and_then(serde_json::Value::as_array))
        .flatten()
        .filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("tool_use"))
        .filter_map(|b| b.get("name").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// apex-hw0c requirement 2, as far as THIS crate can reach it: the encoder may
/// name no tool the caller did not declare. It does NOT pin the acceptance's
/// "the declared carrier name is resolvable by the dispatcher" leg — its
/// "registry surface" is `D2_CARRIER`, a literal in this file, and a rename of
/// `xai_grok_tools::SEARCH_TOOL_NAME` would leave this test green (the const's
/// doc spells out the test that could close that leg).
#[test]
fn declared_search_carrier_name_resolves_in_the_registry_surface() {
    let (call, answer) = d2_client_pair(
        "call_name1",
        vec![d2_def(
            "lookup_shipping_eta",
            serde_json::json!({"type": "object"}),
        )],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    // A static region of the shape a registering preset builds: the carrier is
    // present under the name the registry answers it under — spelled by hand
    // here, since this crate cannot import that name (see the const's doc).
    let region = vec![
        d2_tool(D2_CARRIER),
        d2_tool("use_tool"),
        d2_tool("base_tool"),
    ];
    let caller_names: BTreeSet<String> = region.iter().map(|t| t.name.clone()).collect();
    let msgs = build_messages_request(&d2_armed_req(items, region));

    // (1) Every call the request replays must name a tool the caller declared —
    // a production static region carries exactly the registry's own names (the
    // shell's mapping is cited on `TOOL_SEARCH_CARRIER_NAME`), so naming
    // anything else here is the dispatcher's not-found path.
    for name in d2_replayed_tool_use_names(&msgs) {
        assert!(
            caller_names.contains(&name),
            "the encoder replayed a tool_use naming {name:?}, which the caller's \
             registry surface does not declare ({caller_names:?}) — the dispatcher \
             answers Tool not found for it: {msgs:#?}"
        );
    }

    // (2) The encoder may only ADD names the dispatcher can answer: when the
    // static region declares the carrier it canonicalises THAT entry in place
    // (it declares no carrier of its own), plus the R-1 materialised set and the
    // R-7 placeholder. The carrier-absent half of the rule is pinned by
    // `carrier_absent_admitted_row_declares_no_search_carrier`.
    // The R-7 placeholder and both vendor search declarations are the
    // allow-listed exceptions: none is dispatched locally (the placeholder is
    // never called, `conversation/messages.rs:1567`; the vendor entry is executed
    // by the provider), so none has a dispatcher name to resolve to.
    let answer_names: BTreeSet<String> = ["lookup_shipping_eta"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let allowed: BTreeSet<String> = caller_names
        .union(&answer_names)
        .cloned()
        .chain(std::iter::once("DeferredToolPlaceholder".to_owned()))
        .chain([NFDB_SEARCH_NAME.to_owned(), "tool_search_tool_regex".to_owned()])
        .collect();
    let tools = d2_tool_names(&msgs);
    for name in &tools {
        assert!(
            allowed.contains(name),
            "the encoder declared {name:?} in tools[], a name no dispatcher can \
             resolve (allowed: {allowed:?}); tools[]={tools:?}"
        );
    }

    // (3) One carrier, not two: the caller's static entry is canonicalised in
    // place and the encoder adds no carrier entry of its own.
    assert_eq!(
        tools.iter().filter(|n| n.as_str() == D2_CARRIER).count(),
        1,
        "exactly one search carrier declaration: {tools:?}"
    );
}

/// apex-hw0c: the carrier the encoder canonicalises is the caller's own static
/// entry — the shell declares it from the registry
/// (`xai-grok-shell/src/session/acp_session_impl/sampler_turn.rs:359`
/// `ToolSpec::from(td.clone())`), so the encoder must rewrite THAT entry, in
/// place. Position stability is the point: the R-6 `Last` cache breakpoint is
/// pinned to the last static tool (messages.rs, the R-6 comment above the
/// placeholder block), so appending a second carrier ahead of the placeholder
/// would move the marker.
#[test]
fn search_carrier_canonicalised_in_place_not_appended() {
    let (call, answer) = d2_client_pair(
        "call_inplace",
        vec![d2_def("lookup_eta", serde_json::json!({"type": "object"}))],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let region = vec![
        d2_tool("base_alpha"),
        d2_tool(D2_CARRIER),
        d2_tool("base_beta"),
    ];
    let msgs = build_messages_request(&d2_armed_req(items, region));
    let tools = d2_tool_names(&msgs);
    assert_eq!(
        tools.iter().filter(|n| n.as_str() == D2_CARRIER).count(),
        1,
        "one carrier declaration, not a canonicalised entry plus an append: {tools:?}"
    );
    let carrier_at = tools
        .iter()
        .position(|n| n.as_str() == D2_CARRIER)
        .expect("the row declares the carrier");
    assert_eq!(
        carrier_at, 1,
        "the carrier keeps its static-region index (position-stable): {tools:?}"
    );
    let placeholder_at = tools
        .iter()
        .position(|n| n == "DeferredToolPlaceholder")
        .expect("an admitted row declares the R-7 placeholder");
    assert!(
        carrier_at < placeholder_at,
        "the placeholder keeps its fixed first-slot-after-static index: {tools:?}"
    );

    // Canonicalised, not merely present: the static entry now carries the
    // donor description and the R-3.1 schema, and stays a live tool.
    let json = serde_json::to_value(&msgs).unwrap();
    let entry = &json["tools"][carrier_at];
    assert_eq!(
        entry
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .chars()
            .count(),
        953,
        "the in-place entry is canonicalised to the donor description: {entry:#}"
    );
    let mut required: Vec<String> = entry["input_schema"]["required"]
        .as_array()
        .expect("required[]")
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_owned())
        .collect();
    required.sort();
    assert_eq!(required, vec!["max_results", "query"], "{entry:#}");
    assert_eq!(
        entry.get("defer_loading"),
        None,
        "a live declared tool, not a materialised entry, and not a withheld one \
         either: this admitted row (`d2_armed_req`, `:4714`) leaves the carrier's \
         `exposure` at its default, so `conversation/messages.rs:1535` emits no key: {entry:#}"
    );
}

/// apex-hw0c fix-1 (round-2 M1 and M3 are one bug seen through two lenses):
/// **canonicalise-or-NOTHING**. Five toolsets register no search carrier while
/// admission still admits their rows — the preset sweep and the `admitted()`
/// derivation are on the R-3 declaration block in `conversation/messages.rs` —
/// so such a row asked the encoder to DECLARE a tool nothing can answer while
/// the advertisement sentence actively invited the call.
///
/// So a carrier-absent static region must name the carrier NOWHERE in the
/// request: no `tools[]` entry, no advertisement fragment, and no replayed
/// `tool_use` naming it. That last leg is policy, not a dodged 400: G-16 measured
/// a `tool_reference` block naming a tool `tools[]` does not carry, while the
/// plain-`tool_use`-NAME leg is R-5.2 row 4's measurement (SPEC-W2 G-16b) — a
/// history `tool_use` naming an undeclared tool is ACCEPTED (200, measured on our
/// Vertex route only). Its first live attempt,
/// ~/hts-o-durable/captures/20261008T022136Z-undeclared-tooluse/FINDINGS.md, was
/// VACUOUS (the `tools[]` filter left every tool deferred, so G-18's all-deferred
/// 400 fired first); the verdict's full scope limits and provenance are on the
/// `d2_carrier_declared` gate in `conversation/messages.rs`.
///
/// What this gate does buy sits on the silent side of R-5.2: both halves of the
/// client-carrier pair degrade together (the `d2_carrier_declared` arm yields no
/// name, so the answer half's `paired_id` finds no `tool_use` to close
/// against) and, on this path, the pair never splits — a split pair is the G-20
/// leg. The residual cost is row 2's, not row 1's: the R-1 materialised append is
/// not gated on the carrier, so `tools[]` keeps the promoted names while the
/// history that justified them is gone — R-1.1 violated, "Silent today" per the
/// table, not a 400.
///
/// The row stays admitted — the R-7 placeholder is still emitted — so the
/// absence below can only come from the declaration gate, not from a fixture
/// that was never admitted in the first place.
#[test]
fn carrier_absent_admitted_row_declares_no_search_carrier() {
    let (call, answer) = d2_client_pair(
        "call_carrier_absent",
        vec![d2_def("lookup_eta", serde_json::json!({"type": "object"}))],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    // A carrier-absent surface of exactly the shape those presets build:
    // non-empty (so the row admits), with no `search_tool` in it.
    let region = vec![d2_tool("base_alpha"), d2_tool("base_beta")];
    let req = d2_armed_req(items, region);
    assert!(
        req.search_admission
            .is_some_and(|admission| admission.admitted()),
        "the fixture must be an ADMITTED row, or it proves nothing about the gate"
    );
    let msgs = build_messages_request(&req);

    let tools = d2_tool_names(&msgs);
    assert!(
        tools.iter().any(|n| n == "DeferredToolPlaceholder"),
        "an admitted row still emits the R-7 placeholder — non-vacuity guard: \
         admission is ON here, so a missing carrier is the gate's doing: {tools:?}"
    );
    assert!(
        !tools.iter().any(|n| n == D2_CARRIER),
        "the encoder declared {D2_CARRIER:?} in tools[] on a surface that never \
         registers it; the dispatcher answers Tool not found for every call to it: \
         tools[]={tools:?}"
    );
    assert!(
        d2_advertisement(&msgs).is_none(),
        "the advertisement tells the model to call {D2_CARRIER:?}, which this \
         request does not declare: {:#?}",
        serde_json::to_value(&msgs).unwrap()
    );
    assert!(
        !d2_replayed_tool_use_names(&msgs)
            .iter()
            .any(|name| name == D2_CARRIER),
        "no replayed tool_use may name a carrier the request does not declare: \
         tools[]={tools:?}"
    );
}

/// apex-hw0c requirement 3: the model-facing sentence must render the name the
/// row actually declares. The two carrier slots are parsed OUT of the rendered
/// fragment and looked up in the encoded `tools[]` — no constant is compared
/// with a constant, so a sentence naming an undeclared tool is red here.
///
/// This is a FORWARD invariant, not a guard for the round-2 M1 defect: while the
/// R-3 append existed the sentence and the appended entry were both
/// `TOOL_SEARCH_CARRIER_NAME`, so the lookup below always matched and this test
/// could not go red. `carrier_absent_admitted_row_declares_no_search_carrier`
/// is the one that pins the defect.
#[test]
fn advertisement_names_a_declared_tool() {
    let (call, answer) = d2_client_pair(
        "call_adname",
        vec![d2_def("lookup_eta", serde_json::json!({"type": "object"}))],
    );
    let items = vec![
        ConversationItem::user("hi"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: answer },
        ConversationItem::user("next"),
    ];
    let msgs = build_messages_request(&d2_armed_req(
        items,
        vec![d2_tool("base_tool"), d2_tool(D2_CARRIER)],
    ));
    let fragment = d2_advertisement(&msgs)
        .unwrap_or_else(|| panic!("the admitted row advertises its deferred set: {msgs:#?}"));
    let sentence = fragment
        .split('\n')
        .next()
        .expect("the sentence is the fragment's first line");

    let named = |before: &str, after: &str| -> String {
        sentence
            .split(before)
            .nth(1)
            .unwrap_or_else(|| panic!("the sentence carries a {before:?} slot: {sentence:?}"))
            .split(after)
            .next()
            .unwrap_or_else(|| panic!("the {before:?} slot closes with {after:?}: {sentence:?}"))
            .to_owned()
    };
    let via = named("available via ", ". Their schemas");
    let use_ = named("Use ", " with query");

    let tools = d2_tool_names(&msgs);
    for name in [&via, &use_] {
        assert!(
            tools.iter().any(|t| t == name),
            "the advertisement names {name:?}, which the request does not declare \
             (the model would be told to call an undeclared tool); tools[]={tools:?}, \
             sentence={sentence:?}"
        );
    }
    assert_eq!(
        via, use_,
        "both carrier slots name the same tool: {sentence:?}"
    );
}

// ============================================================================
// apex-nfdb (MSGVENDORDECL-1) — the vendor search declaration on Messages.
//
// Entry bytes are pinned from the 200-returning probe at
// ~/hts-o-durable/captures/20261008T011235Z-vertex-native-search/A1-nobeta.req.json,
// whose `tools[]` carries exactly one search entry, serialising to
//   {"type":"tool_search_tool_bm25_20251119","name":"tool_search_tool_bm25"}
// — `name` is NOT the dated slug, and the entry carries neither `defer_loading`
// nor `cache_control`. Every assertion below goes through `build_messages_request`,
// the real encoder: `MessagesRequestBuilder::tool()` would pass whether or not the
// encoder ever emits the entry.
// ============================================================================

const NFDB_SEARCH_TYPE: &str = "tool_search_tool_bm25_20251119";
const NFDB_SEARCH_NAME: &str = "tool_search_tool_bm25";

/// The surface N1/N2/N4/N5/N6 share: three static client tools, so the R-6 `Last`
/// breakpoint has a defined target at index 2.
fn nfdb_tools() -> Vec<ToolSpec> {
    nfdb_tools_n(3)
}

/// N3's variable-count surface.
fn nfdb_tools_n(n: usize) -> Vec<ToolSpec> {
    (0..n).map(|i| d2_tool(&format!("t{i}"))).collect()
}

/// The N-series base: one user turn over `tools`, with NO admission and no
/// breakpoint. The three named builders below add those, so no callsite passes
/// an anonymous `true` / `None` (AGENTS §7).
fn nfdb_req(tools: Vec<ToolSpec>) -> ConversationRequest {
    ConversationRequest::from_items(vec![ConversationItem::user("go")])
        .with_model("test-model")
        .with_tools(tools)
}

/// The row's `supports_search_tool = true`. `SearchAdmission::for_row` is the only
/// construction path (ruling D1), and it takes the surface off the request itself,
/// so the pair cannot desync from `req.tools`.
fn nfdb_admitted(mut req: ConversationRequest) -> ConversationRequest {
    req.search_admission = Some(SearchAdmission::for_row(true, &req.tools));
    req
}

/// The row's `supports_search_tool = false`: the field is present, un-admitted.
/// The third N2 arm covers the distinct state where the field is absent entirely.
fn nfdb_row_flag_off(mut req: ConversationRequest) -> ConversationRequest {
    req.search_admission = Some(SearchAdmission::for_row(false, &req.tools));
    req
}

/// `tool_cache_breakpoint = Last` — R-6's stamp site.
fn nfdb_last_breakpoint(mut req: ConversationRequest) -> ConversationRequest {
    req.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
    req
}

/// The encoded `tools[]` as JSON — the bytes that actually leave.
fn nfdb_tools_json(req: &ConversationRequest) -> Vec<serde_json::Value> {
    serde_json::to_value(build_messages_request(req))
        .unwrap()
        .pointer("/tools")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn nfdb_search_entries(req: &ConversationRequest) -> Vec<serde_json::Value> {
    nfdb_tools_json(req)
        .into_iter()
        .filter(|t| t.get("type").and_then(serde_json::Value::as_str) == Some(NFDB_SEARCH_TYPE))
        .collect()
}

/// N1: an admitted `messages` row declares the vendor search entry exactly once,
/// with the capture's `type`/`name` pair.
#[test]
fn nfdb_n1_admitted_row_declares_the_vendor_search_entry() {
    let req = nfdb_admitted(nfdb_req(nfdb_tools()));
    let msgs = build_messages_request(&req);

    let servers: Vec<&ToolParam> = msgs
        .tools()
        .expect("tools projected")
        .iter()
        .filter(|t| matches!(t, ToolParam::Server(_)))
        .collect();
    assert_eq!(
        servers.len(),
        1,
        "an admitted row defaults to the BM25 vendor search variant: {:?}",
        msgs.tools().expect("tools projected")
    );

    let entries = nfdb_search_entries(&req);
    assert_eq!(
        entries.len(),
        1,
        "exactly one {NFDB_SEARCH_TYPE} entry in tools[]: {:?}",
        nfdb_tools_json(&req)
    );
    assert_eq!(
        entries[0],
        serde_json::json!({ "type": NFDB_SEARCH_TYPE, "name": NFDB_SEARCH_NAME }),
        "the entry is the capture's pair and nothing else: {}",
        entries[0]
    );
}

/// Byte offset of the first `cache_control` inside the serialised `tools[]`
/// array. R-6's promise is that this offset does not move; scoping the search to
/// the array keeps the message-block marker (which `apply_cache_breakpoints`
/// stamps on the user text block) out of the measurement.
fn nfdb_tool_marker_offset(req: &ConversationRequest) -> Option<usize> {
    let arr = serde_json::to_value(build_messages_request(req))
        .unwrap()
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    serde_json::to_string(&arr)
        .unwrap()
        .find("\"cache_control\"")
}

/// Indices of the `tools[]` entries carrying a `cache_control` marker — the
/// shape `nfdb_n4` measures and `lk0d_e` compares across admission states.
fn nfdb_marker_indices(tools: &[serde_json::Value]) -> Vec<usize> {
    tools
        .iter()
        .enumerate()
        .filter(|(_, t)| t.get("cache_control").is_some())
        .map(|(i, _)| i)
        .collect()
}

/// N2: `supports_search_tool=false` emits no search entry and is byte-identical
/// to HEAD. The two literals are `build_messages_request`'s own output captured at
/// `50bccd2e` with the encoder unmodified, not hand-built expectations. The
/// equality is also structural: the item's entire product delta is one block
/// guarded by `req.search_admission.is_some_and(SearchAdmission::admitted)`
/// (`conversation/messages.rs:1741`), so an un-admitted route cannot reach it — the
/// literals are what would catch a future guard that let it.
#[test]
fn nfdb_n2_unadmitted_row_is_byte_identical_to_head() {
    const HEAD_UNADMITTED_LAST: &str = r#"{"model":"test-model","messages":[{"role":"user","content":[{"type":"text","text":"go","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"tools":[{"name":"t0","description":"the t0 tool","input_schema":{"type":"object","properties":{}}},{"name":"t1","description":"the t1 tool","input_schema":{"type":"object","properties":{}}},{"name":"t2","description":"the t2 tool","input_schema":{"type":"object","properties":{}},"cache_control":{"type":"ephemeral"}}]}"#;
    const HEAD_UNADMITTED_NO_BREAKPOINT: &str = r#"{"model":"test-model","messages":[{"role":"user","content":[{"type":"text","text":"go","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"tools":[{"name":"t0","description":"the t0 tool","input_schema":{"type":"object","properties":{}}},{"name":"t1","description":"the t1 tool","input_schema":{"type":"object","properties":{}}},{"name":"t2","description":"the t2 tool","input_schema":{"type":"object","properties":{}}}]}"#;

    let no_admission = nfdb_last_breakpoint(nfdb_req(nfdb_tools()));
    for (label, req, head) in [
        (
            "admission off + Last",
            nfdb_last_breakpoint(nfdb_row_flag_off(nfdb_req(nfdb_tools()))),
            HEAD_UNADMITTED_LAST,
        ),
        (
            "admission off + no breakpoint",
            nfdb_row_flag_off(nfdb_req(nfdb_tools())),
            HEAD_UNADMITTED_NO_BREAKPOINT,
        ),
        (
            "no admission field at all + Last",
            no_admission,
            HEAD_UNADMITTED_LAST,
        ),
    ] {
        let wire = serde_json::to_string(&build_messages_request(&req)).unwrap();
        assert_eq!(
            wire, head,
            "the un-admitted route must stay byte-identical to HEAD ({label}); got {wire}"
        );
        assert!(
            nfdb_search_entries(&req).is_empty(),
            "no search entry on an un-admitted row ({label}): {:?}",
            nfdb_tools_json(&req)
        );
    }
}

/// N3: one declaration per request, never one per tool.
#[test]
fn nfdb_n3_admitted_row_declares_the_entry_once_however_many_tools() {
    let req = nfdb_admitted(nfdb_req(nfdb_tools_n(30)));
    let entries = nfdb_search_entries(&req);
    assert_eq!(
        entries.len(),
        1,
        "30 admitted tools must still yield exactly one vendor entry, not one per tool: {:?}",
        nfdb_tools_json(&req)
    );
    assert_eq!(
        nfdb_tools_json(&req)
            .iter()
            .filter(|t| t.get("name").and_then(serde_json::Value::as_str) == Some(NFDB_SEARCH_NAME))
            .count(),
        1,
        "the entry is not duplicated under any other key: {:?}",
        nfdb_tools_json(&req)
    );
}

/// N4: the vendor entry is appended AFTER the R-6 stamp site, so the marker
/// stays on the last static client tool and its byte offset does not move. This
/// is the guard against the silent failure brief §3 describes.
#[test]
fn nfdb_n4_vendor_entry_never_collects_the_r6_cache_marker() {
    let admitted = nfdb_last_breakpoint(nfdb_admitted(nfdb_req(nfdb_tools())));
    let unadmitted = nfdb_last_breakpoint(nfdb_row_flag_off(nfdb_req(nfdb_tools())));

    let tools = nfdb_tools_json(&admitted);
    let marked = nfdb_marker_indices(&tools);
    assert_eq!(
        marked,
        vec![2],
        "exactly one marker, on the last STATIC client tool (index 2), never on the vendor \
         entry or the placeholder: {tools:#?}"
    );
    assert_eq!(
        tools[2].get("name").and_then(serde_json::Value::as_str),
        Some("t2"),
        "the marked entry is the last static client tool: {tools:#?}"
    );

    let search_idx = tools
        .iter()
        .position(|t| t.get("type").and_then(serde_json::Value::as_str) == Some(NFDB_SEARCH_TYPE))
        .expect("the admitted row carries the vendor entry");
    assert!(
        search_idx > marked[0],
        "the whole point of N4: the append sits AFTER the R-6 stamp site, so the \
         marker stays on the last static client tool — vendor at {search_idx}, \
         marker at {marked:?}: {tools:#?}"
    );
    assert!(
        tools[search_idx].get("cache_control").is_none(),
        "the vendor entry must not collect the marker: {:#}",
        tools[search_idx]
    );

    assert_eq!(
        nfdb_tool_marker_offset(&admitted),
        nfdb_tool_marker_offset(&unadmitted),
        "the marker's byte offset inside tools[] must be unchanged by the append (R-6 \
         promotion-invariance)"
    );
    assert!(
        nfdb_tool_marker_offset(&admitted).is_some(),
        "the admitted row still has a marker at all: {:#?}",
        nfdb_tools_json(&admitted)
    );
}

/// N5: the capture's entry serialises exactly `type` + `name`. The affirmative
/// evidence is `A1-nobeta.req.json` (HTTP 200), whose vendor entry carries neither
/// `cache_control` nor `defer_loading`. `N1-all-deferred` is the on-point negative
/// control for `defer_loading` — in that request this entry itself carries
/// `defer_loading: true` and the body is refused ("At least one tool must have
/// defer_loading=false"). `N2-cc-on-deferred` is NOT a control on this entry: its
/// 400 names `lookup_weather`, a custom entry that carried both keys; this entry
/// declares no `defer_loading`, so it never engages that provider rule.
#[test]
fn nfdb_n5_vendor_entry_serialises_neither_cache_control_nor_defer_loading() {
    let req = nfdb_last_breakpoint(nfdb_admitted(nfdb_req(nfdb_tools())));
    let entries = nfdb_search_entries(&req);
    assert_eq!(entries.len(), 1, "{:#?}", nfdb_tools_json(&req));
    let entry = &entries[0];
    assert!(
        entry.get("cache_control").is_none(),
        "cache_control leaked: {entry}"
    );
    assert!(
        entry.get("defer_loading").is_none(),
        "defer_loading leaked: {entry}"
    );
    assert_eq!(
        entry.as_object().map(|m| m.len()),
        Some(2),
        "the entry is exactly type + name: {entry}"
    );
}

/// N6: the append is suppressed when the request's own `req.server_tools` already
/// projected this declaration — brief §2's "exactly once per request" is a rule
/// about the projected array, not about the new block alone. Both request fields
/// are written from ONE `SamplingConfig`
/// (`xai-chat-state/src/actor/request_builder.rs:88` and `:106`) and the
/// `FieldSource::ProxyRow` / `FieldSource::Config` rungs can carry the member
/// (`xai-grok-shell/src/agent/config.rs:4606-4616`), so the two authors are live
/// together. Only the DATED spelling is exercised: the config layer canonicalises
/// the `tool_search` family alias to it before `server_tools` is stored
/// (`xai-grok-shell/src/agent/config.rs:6701`, `:6708-6718`, `:6727-6745`), so an
/// uncanonicalised alias never reaches the encoder — and if it did,
/// `server_tool_from_type` has no arm for the bare token and its
/// `_ => return None` (`src/messages.rs:1236`, fn at `:1047`) drops the member, so
/// the append would still fire and still fire exactly once.
#[test]
fn nfdb_n6_admitted_row_never_declares_the_vendor_entry_twice() {
    let mut req = nfdb_admitted(nfdb_req(nfdb_tools()));
    req.server_tools = Some(vec![NFDB_SEARCH_TYPE.to_owned()]);

    let tools = nfdb_tools_json(&req);
    let typed = tools
        .iter()
        .filter(|t| t.get("type").and_then(serde_json::Value::as_str) == Some(NFDB_SEARCH_TYPE))
        .count();
    assert_eq!(
        typed, 1,
        "an admitted row whose config also selects {NFDB_SEARCH_TYPE} must declare it \
         exactly once — not once as the config member and again as the apex-nfdb \
         append, since one `SamplingConfig` writes both request fields \
         (`xai-chat-state/src/actor/request_builder.rs:88`, `:106`): {tools:#?}"
    );
    assert_eq!(
        tools
            .iter()
            .filter(|t| t.get("name").and_then(serde_json::Value::as_str) == Some(NFDB_SEARCH_NAME))
            .count(),
        1,
        "exactly one entry carries the capture's name {NFDB_SEARCH_NAME}: {tools:#?}"
    );
    // The guard must not DELETE the declaration: the config member survives, and
    // the static region + R-7 placeholder are untouched.
    assert_eq!(
        tools
            .iter()
            .filter_map(|t| t.get("name").and_then(serde_json::Value::as_str))
            .count(),
        5,
        "three static tools + the placeholder + the BM25 vendor declaration: {tools:#?}"
    );
}

/// N6b: the guard is keyed on THIS declaration, so it must not over-suppress. An
/// admitted row whose config selects a different server-tool member still gets the
/// vendor entry appended beside it.
#[test]
fn nfdb_n6b_other_server_tool_members_do_not_suppress_the_vendor_entry() {
    let mut req = nfdb_admitted(nfdb_req(nfdb_tools()));
    req.server_tools = Some(vec!["web_search_20250305".to_owned()]);

    let tools = nfdb_tools_json(&req);
    assert_eq!(
        nfdb_search_entries(&req).len(),
        1,
        "an unrelated server-tool member must not suppress the vendor declaration: {tools:#?}"
    );
    assert!(
        tools
            .iter()
            .any(|t| t.get("name").and_then(serde_json::Value::as_str) == Some("web_search")),
        "the configured web_search member must still be projected: {tools:#?}"
    );
}

/// N7: the append site and the config-side producer are two authors of the same
/// declaration, and this pins them together. N1 compares against this file's own
/// `NFDB_SEARCH_NAME`, so on its own it cannot see the append site drifting from
/// `server_tool_from_type`'s arm (`src/messages.rs:1216-1222`); this compares the
/// two emitted byte streams directly, which is the coupling the second author needs.
#[test]
fn nfdb_n7_append_site_and_the_producer_arm_stay_identical() {
    let req = nfdb_admitted(nfdb_req(nfdb_tools()));
    let entries = nfdb_search_entries(&req);
    assert_eq!(entries.len(), 1, "{:#?}", nfdb_tools_json(&req));
    let produced = crate::messages::server_tool_from_type(NFDB_SEARCH_TYPE)
        .expect("the dated slug must stay in server_tool_from_type's map");
    assert_eq!(
        entries[0],
        serde_json::to_value(&produced).unwrap(),
        "the entry the encoder appends drifted from the one \
         `server_tool_from_type({NFDB_SEARCH_TYPE})` builds: the vendor name is \
         authored twice (`conversation/messages.rs`, the apex-nfdb append, and \
         `src/messages.rs:1216`) and a rename must move both"
    );
}

// ============================================================================
// apex-lk0d (MSGDEFERLOWER-1) — Messages must LOWER `ToolExposure::Deferred`
// onto the static client tool's own `tools[]` entry.
//
// The deferral DECISION is route-neutral and already runs: `turn_base_tool_specs`
// (`xai-grok-shell/src/session/acp_session_impl/sampler_turn.rs:346-366`) sets
// `spec.exposure = ToolExposure::Deferred` from
// `models_manager.model_deferred_tools(current_model)`. Responses consumes it
// (`conversation/responses.rs:834`); Messages did not — at the pinned base
// `ef167848` its static map hardcoded `defer_loading: None`
// (`git show ef167848:crates/codegen/xai-grok-sampling-types/src/conversation/messages.rs`,
// line 1525), so a real built-in could never be withheld on a claude row.
//
// Why this seam and not another (measured, do not re-litigate):
// ~/hts-o-durable/captures/20261008T130337Z-messages-defer-real-builtin/VERDICT.txt
// = REAL-BUILTIN-SURFACED — with `read_file` and `search_replace` carrying
// `defer_loading: true` in `tools[]`, the provider searched the request's OWN
// `tools[]` and emitted `tool_use(read_file)`, `stop_reason: tool_use`. The corpus
// Lane N searches is the body this encoder writes.
// ============================================================================

/// A static client tool the shell's decision has already marked withheld — the
/// `ToolSpec` `turn_base_tool_specs` emits for a name in
/// `model_deferred_tools(current_model)` (`sampler_turn.rs:361`).
fn lk0d_withheld_tool(name: &str) -> ToolSpec {
    ToolSpec {
        exposure: ToolExposure::Deferred,
        ..d2_tool(name)
    }
}

/// `nfdb_tools()`'s three-tool surface with `t1` withheld: the R-6 `Last` target
/// stays at index 2 and the withheld entry sits inside the static region.
fn lk0d_surface() -> Vec<ToolSpec> {
    vec![d2_tool("t0"), lk0d_withheld_tool("t1"), d2_tool("t2")]
}

/// The same shape with nothing withheld — the byte-identity baseline.
fn lk0d_surface_all_immediate() -> Vec<ToolSpec> {
    nfdb_tools()
}

/// The projected `tools[]` names in order (every entry this file exercises
/// carries a `name`, including the dated server members).
fn lk0d_tool_names(req: &ConversationRequest) -> Vec<String> {
    nfdb_tools_json(req)
        .iter()
        .filter_map(|t| {
            t.get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// The `defer_loading` value each projected entry carries, in order.
fn lk0d_defer_flags(req: &ConversationRequest) -> Vec<Option<bool>> {
    nfdb_tools_json(req)
        .iter()
        .map(|t| t.get("defer_loading").and_then(|v| v.as_bool()))
        .collect()
}

/// (a) The RED check: an admitted row must lower `ToolExposure::Deferred` to
/// `defer_loading: true` on the withheld built-in's own entry, and change nothing
/// else in `tools[]`.
#[test]
fn lk0d_a_admitted_row_lowers_deferred_exposure_on_a_static_tool() {
    let withheld = nfdb_admitted(nfdb_req(lk0d_surface()));
    let plain = nfdb_admitted(nfdb_req(lk0d_surface_all_immediate()));

    // Derived from the encoder's own admitted output rather than hand-built: the
    // ONE difference a withheld tool may make is the one key on `t1`.
    let mut expected = nfdb_tools_json(&plain);
    expected[1]["defer_loading"] = serde_json::json!(true);

    assert_eq!(
        nfdb_tools_json(&withheld),
        expected,
        "an admitted row must mark the withheld static tool `t1` with \
         `defer_loading: true` and change nothing else in tools[] (R-1.5: the \
         tool keeps its full declaration — the lowering withholds, it does not drop)"
    );
    assert_eq!(
        lk0d_defer_flags(&withheld),
        vec![None, Some(true), None, Some(true), None],
        "[t0, t1(withheld), t2, DeferredToolPlaceholder, bm25] — the R-7 \
         placeholder is KEPT (donor parity, R-7.4; the ruling in brief §5 is \
         unmade, so the default applies) and the vendor entry stays non-deferred"
    );
}

/// (b) THE LOAD-BEARING CHECK — byte identity. Nothing is withheld unless the row
/// admits, so an un-admitted surface that contains a deferred tool, and an
/// admitted surface with nothing withheld, both serialise with NO `defer_loading`
/// key and stay byte-identical to HEAD. This is what protects the rest of the
/// corpus (SPEC-W2 G-16b); it is also the guard the named mutant dies on.
#[test]
fn lk0d_b_byte_identity_when_nothing_is_withheld() {
    // `build_messages_request`'s own output for this exact three-tool surface,
    // byte-identical to the literal `nfdb_n2_unadmitted_row_is_byte_identical_to_head`
    // pins from `50bccd2e` and re-verified green against THIS cut's pre-edit bytes.
    // The literal is on-point because the pre-cut encoder never read `exposure`,
    // so a deferred `t1` could not have altered it.
    //
    // That makes this a verbatim second copy of nfdb_n2's
    // `HEAD_UNADMITTED_NO_BREAKPOINT` (above in this file). Kept as two copies on
    // purpose: nfdb_n2 witnesses the un-admitted route with nothing withheld and
    // this one witnesses it with a withheld tool, so a single shared const would
    // let one edit silence both guards at once.
    const HEAD_STATIC_REGION: &str = r#"{"model":"test-model","messages":[{"role":"user","content":[{"type":"text","text":"go","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"tools":[{"name":"t0","description":"the t0 tool","input_schema":{"type":"object","properties":{}}},{"name":"t1","description":"the t1 tool","input_schema":{"type":"object","properties":{}}},{"name":"t2","description":"the t2 tool","input_schema":{"type":"object","properties":{}}}]}"#;

    for (label, withheld, plain) in [
        (
            "un-admitted (supports_search_tool=false) + withheld t1",
            nfdb_row_flag_off(nfdb_req(lk0d_surface())),
            nfdb_row_flag_off(nfdb_req(lk0d_surface_all_immediate())),
        ),
        (
            "no admission field at all + withheld t1",
            nfdb_req(lk0d_surface()),
            nfdb_req(lk0d_surface_all_immediate()),
        ),
    ] {
        let wire = serde_json::to_string(&build_messages_request(&withheld)).unwrap();
        assert_eq!(
            wire, HEAD_STATIC_REGION,
            "the un-admitted route must stay byte-identical to HEAD even when the \
             surface marks a tool deferred ({label}); got {wire}"
        );
        assert_eq!(
            wire,
            serde_json::to_string(&build_messages_request(&plain)).unwrap(),
            "a deferred exposure must be invisible on an un-admitted row ({label})"
        );
        assert_eq!(
            lk0d_defer_flags(&withheld),
            vec![None; 3],
            "no `defer_loading` key may reach an un-admitted tools[] ({label})"
        );
    }

    // The admitted row with NOTHING withheld: the static region keeps emitting no
    // key at all, so it is byte-identical to pre-cut; only the placeholder (which
    // apex-waj.36 already emitted) carries the marker.
    let plain_admitted = nfdb_admitted(nfdb_req(lk0d_surface_all_immediate()));
    assert_eq!(
        lk0d_defer_flags(&plain_admitted),
        vec![None, None, None, Some(true), None],
        "an admitted row that withholds nothing must add no key to any static entry"
    );

    // The same admitted surface measured against HEAD's BYTES rather than against
    // key absence — brief §4 check 2 names both surfaces, and all three `HEAD_*`
    // literals in this file (nfdb_n2's two, plus the one above) pin un-admitted
    // bodies. Strip the placeholder and both vendor search declarations
    // out of the encoder's own admitted body and what is left of
    // `tools[]` must be HEAD's static region verbatim. Derived from this encoder's
    // output plus the literal above, so it is not a hand-built expectation.
    let mut admitted_body = serde_json::to_value(build_messages_request(&plain_admitted)).unwrap();
    let admitted_tools = admitted_body
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
        .expect("tools[] projected");
    admitted_tools.retain(|t| {
        t.get("name").and_then(serde_json::Value::as_str) != Some("DeferredToolPlaceholder")
            && !matches!(t.get("type").and_then(serde_json::Value::as_str),
                Some(NFDB_SEARCH_TYPE | "tool_search_tool_regex_20251119"))
    });
    let head_body: serde_json::Value = serde_json::from_str(HEAD_STATIC_REGION).unwrap();
    assert_eq!(
        serde_json::to_string(admitted_tools).unwrap(),
        serde_json::to_string(&head_body["tools"]).unwrap(),
        "the admitted row with nothing withheld must serialise the same static-region \
         bytes as HEAD once the appended entries are removed; got {admitted_tools:?}"
    );
}

/// (c) R-1.6 donor divergence: `Some(false)` is NEVER emitted on a static entry.
/// The field's own doc (`src/messages.rs:614-621`) records that emitting
/// `"defer_loading": false` diverges from the donor, and the lowering is written
/// as `(..).then_some(true)` so the `false` value is unrepresentable — this pins
/// that across every admission state, including an un-withheld static region beside
/// a withheld one.
#[test]
fn lk0d_c_no_entry_ever_carries_defer_loading_false() {
    for (label, req) in [
        (
            "admitted + withheld",
            nfdb_admitted(nfdb_req(lk0d_surface())),
        ),
        (
            "admitted + nothing withheld",
            nfdb_admitted(nfdb_req(lk0d_surface_all_immediate())),
        ),
        (
            "un-admitted + withheld",
            nfdb_row_flag_off(nfdb_req(lk0d_surface())),
        ),
        ("no admission field + withheld", nfdb_req(lk0d_surface())),
    ] {
        assert!(
            !lk0d_defer_flags(&req).contains(&Some(false)),
            "a `false` defer_loading on a tools[] entry is the R-1.6 donor \
             divergence ({label}): {:?}",
            lk0d_defer_flags(&req)
        );
    }
}

/// (d) SPEC-W2 G-18, pinned from OUR side. The live endpoint refuses an
/// all-deferred `tools[]` with "At least one tool must have defer_loading=false.
/// All tools cannot be deferred."
/// (`~/hts-o-durable/captures/20261008T011235Z-vertex-native-search/N1-all-deferred`,
/// HTTP 400). This test says out loud what the encoder does: it does NOT withhold
/// the deferral when every static tool is deferred — it emits every static entry
/// with `defer_loading: true`, and the admitted row escapes the 400 only because
/// both vendor search declarations remain non-deferred. The
/// H-12 lint is observe-only in release (`xai-grok-sampler/src/client.rs:1845-1870`),
/// so nothing here repairs such a body.
#[test]
fn lk0d_d_all_deferred_admitted_surface_emits_every_static_entry_deferred() {
    let all_withheld = nfdb_admitted(nfdb_req(vec![
        lk0d_withheld_tool("t0"),
        lk0d_withheld_tool("t1"),
        lk0d_withheld_tool("t2"),
    ]));
    assert_eq!(
        lk0d_defer_flags(&all_withheld),
        vec![Some(true), Some(true), Some(true), Some(true), None],
        "the encoder lowers every withheld static tool and keeps the \
         BM25 vendor search declaration non-deferred"
    );

    let mut body = serde_json::to_value(build_messages_request(&all_withheld)).unwrap();
    assert!(
        crate::conversation::outbound_lint::lint_outbound_request(
            crate::conversation::projection::Boundary::Vertex,
            &body,
        )
        .iter()
        .all(|v| v.rule != "H-12"),
        "the shipped body clears H-12 only via the vendor entry: {body}"
    );

    // Removing both non-deferred search declarations leaves the rejected all-deferred shape.
    let tools = body
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
        .expect("tools[] projected");
    tools.retain(|t| !matches!(t.get("type").and_then(serde_json::Value::as_str),
        Some(NFDB_SEARCH_TYPE | "tool_search_tool_regex_20251119")));
    let violations = crate::conversation::outbound_lint::lint_outbound_request(
        crate::conversation::projection::Boundary::Vertex,
        &body,
    );
    assert!(
        violations.iter().any(|v| v.rule == "H-12"),
        "with the vendor member removed the same body is all-deferred and H-12 \
         must name it (G-18): {violations:?}"
    );
}

/// (e) The R-7 placeholder and the apex-nfdb vendor append keep their positions
/// when a real static entry starts carrying `defer_loading` — stated as equality
/// against the same encoder over the all-immediate surface, so it is a position
/// claim and not a hand-built expectation. The byte-offset leg of `nfdb_n4` stays
/// on the all-immediate pair on purpose: a withheld entry inserts a key AHEAD of
/// the R-6 marker and moves that offset by design, which is this cut's intended
/// consequence, not an R-6 regression.
#[test]
fn lk0d_e_deferred_static_entries_do_not_move_the_placeholder_or_the_append() {
    let withheld = nfdb_last_breakpoint(nfdb_admitted(nfdb_req(lk0d_surface())));
    let plain = nfdb_last_breakpoint(nfdb_admitted(nfdb_req(lk0d_surface_all_immediate())));

    assert_eq!(
        lk0d_tool_names(&withheld),
        lk0d_tool_names(&plain),
        "withholding a static tool must not add, drop or reorder a tools[] entry"
    );
    assert_eq!(
        nfdb_marker_indices(&nfdb_tools_json(&withheld)),
        nfdb_marker_indices(&nfdb_tools_json(&plain)),
        "the R-6 marker must stay pinned to the last STATIC client tool (index 2) \
         and never migrate onto the withheld entry, the placeholder or the vendor \
         member (`conversation/messages.rs:1556-1559` is the stamp site)"
    );
    assert_eq!(
        lk0d_tool_names(&withheld),
        vec![
            "t0",
            "t1",
            "t2",
            "DeferredToolPlaceholder",
            NFDB_SEARCH_NAME,
        ],
        "static region, then the R-7 placeholder, then the vendor append (after the \
         R-6 stamp site — see nfdb_n4)"
    );
}

/// (f) The wire shape this cut makes newly reachable, pinned because nothing
/// else in the repo exercises it. With the row key `tools_cache_breakpoint =
/// "last"` the R-6 marker is stamped on the LAST static client tool
/// (`conversation/messages.rs:1543-1561`, the write at `:1559`) — and when that
/// very entry is withheld it now also carries `defer_loading: true` (`:1535`),
/// so the two keys land on one `tools[]` object. Pre-cut the co-occurrence was
/// unrepresentable: that field was hardcoded `None` there
/// (`git show ef167848:…/conversation/messages.rs`, line 1525) and the only
/// entries that carried the key sat after the stamp site.
///
/// THE PROVIDER REFUSES THIS BODY, so nothing here may be quoted as provider
/// acceptance. `~/hts-o-durable/captures/20261008T011235Z-vertex-native-search/N2-cc-on-deferred`
/// is HTTP 400 (`.status`) reading "Tool 'lookup_weather' cannot have both
/// defer_loading=true and cache_control set. Tools with defer_loading cannot use
/// prompt caching." (`.resp.raw`); in `.req.json` `lookup_weather` is the only
/// `tools[]` member carrying both keys, while `lookup_shipping_eta` carries
/// `defer_loading: true` alone and is not named. The 200 arms of
/// `~/hts-o-durable/captures/20261008T130337Z-messages-defer-real-builtin` never
/// show the pair either — `B.req.json` and `C.req.json`, 3 tools each,
/// `defer_loading` on two, `cache_control` on none.
///
/// Why a refused shape is pinned anyway: the marker exists only on a row that
/// opts in, and neither the bake nor this machine's local config opts in —
/// `tools_cache_breakpoint` appears 0 times in
/// `crates/codegen/xai-grok-models/default_models.json` and 0 times in this
/// machine's `~/.grok/config.toml`, and the string resolves to
/// `ToolCacheBreakpoint` only at
/// `xai-grok-shell/src/agent/config.rs:6881-6895`. That is the full extent of
/// what this file can exclude: a proxy-served row may set the same key
/// (`xai-grok-shell/src/agent/config.rs:4572-4574`, `FieldSource::ProxyRow`), so
/// the pair being unreachable is a deployment fact, not a code guarantee. No
/// local check flags it either: `conversation/outbound_lint.rs` has no rule that
/// reads `cache_control`, and its `tools[]` all-deferred rule reads
/// `defer_loading` alone (`conversation/outbound_lint.rs:533-535`), while the
/// lint gate is a debug-only panic
/// (`xai-grok-sampler/src/client.rs:1845-1870`). Whether to suppress the marker
/// on a withheld last tool, lint the pair, or rule it unreachable is booked as
/// bead `apex-y6wu.1` — it is outside this cut's "THE CHANGE (nothing else)".
/// Until that ruling lands, this test is the only witness that the pair is
/// reachable from `Last`. The §6 harness capture must exercise it before row G's
/// bake is banked as firing, exactly like the append's unproven shipped position
/// (`conversation/messages.rs:1738-1740`).
#[test]
fn lk0d_f_the_r6_marker_and_defer_loading_can_land_on_one_static_entry() {
    let withheld_last = nfdb_last_breakpoint(nfdb_admitted(nfdb_req(vec![
        d2_tool("t0"),
        d2_tool("t1"),
        lk0d_withheld_tool("t2"),
    ])));
    let plain = nfdb_last_breakpoint(nfdb_admitted(nfdb_req(lk0d_surface_all_immediate())));

    let tools = nfdb_tools_json(&withheld_last);
    // Whole-object: derived from the same encoder over the all-immediate pair,
    // so the ONE permitted difference is the key on the marked entry.
    let mut expected = nfdb_tools_json(&plain);
    expected[2]["defer_loading"] = serde_json::json!(true);

    assert_eq!(
        tools, expected,
        "withholding the LAST static tool puts `defer_loading: true` on the very \
         entry the R-6 marker sits on (index 2) and changes no other byte of \
         tools[]. The pinned body is a PROVIDER-400 WITNESS, not endorsed bytes: \
         the endpoint refuses `cache_control` + `defer_loading` on one entry \
         (capture 20261008T011235Z-vertex-native-search/N2-cc-on-deferred; the \
         suppress-or-lint ruling is booked as apex-y6wu.1): {tools:#?}"
    );
}

use crate as k0_types;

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
    shapes
        .into_iter()
        .map(|(name, middle)| {
            let mut items = vec![
                Item::system("Use the account tools."),
                Item::user("Find my account."),
            ];
            items.extend(middle);
            items.push(Item::user("Continue with the account."));
            let tools = [
                "search_tool",
                "tool_search_tool_regex",
                "lookup",
                "read_account",
            ]
            .into_iter()
            .map(|name| ToolSpec {
                name: name.into(),
                description: Some(format!("{name} description")),
                parameters: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
                exposure: k0_types::ToolExposure::default(),

                namespace: None,
            })
            .collect();
            let mut request = ConversationRequest::from_items(items).with_tools(tools);
            request.cache_ttl = Some("1h".into());
            request.tool_cache_breakpoint = Some(k0_types::ToolCacheBreakpoint::Last);
            (name, request)
        })
        .collect()
}

#[test]
fn messages_no_plan_preserves_pin_body() {
    let observed: Vec<_> = k0_no_plan_requests()
        .into_iter()
        .map(|(name, request)| {
            let body = build_messages_request(&request);
            (name, serde_json::to_string(&body).unwrap())
        })
        .collect();
    // Frozen from bb3a3f50 production before any counterfactual.
    let expected = [
        (
            "native-completed",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"tool_use","id":"srvtoolu_k0","name":"tool_search_tool_regex","input":{"query":"lookup account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"srvtoolu_k0","content":[{"type":"tool_reference","tool_name":"lookup"},{"type":"tool_reference","tool_name":"read_account"}]},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "native-pending",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "native-unpaired-result",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 2 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "native-empty",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "native-error",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "native-unbacked",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 1 tool"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "native-split",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"assistant","content":[{"type":"text","text":"checking the account"},{"type":"tool_use","id":"client_k0","name":"lookup","input":{"query":"account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"client_k0","content":"account found","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 2 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "native-pending-handoff",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"checking the account"},{"type":"tool_use","id":"client_k0","name":"lookup","input":{"query":"account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"client_k0","content":"account found"},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "responses-only-completed",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"tool_use","id":"call_k0","name":"search_tool","input":{"query":"select:lookup,read_account","limit":2}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_k0","content":[{"type":"tool_reference","tool_name":"lookup"},{"type":"tool_reference","tool_name":"read_account"}]},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "responses-only-pending",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "responses-only-unpaired-output",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 2 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "responses-only-empty",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "responses-only-error",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "responses-only-split",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"assistant","content":[{"type":"text","text":"checking the account"},{"type":"tool_use","id":"client_k0","name":"lookup","input":{"query":"account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"client_k0","content":"account found","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 2 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "mixed-families",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"assistant","content":[{"type":"tool_use","id":"srvtoolu_k0","name":"tool_search_tool_regex","input":{"query":"lookup account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"srvtoolu_k0","content":[{"type":"tool_reference","tool_name":"lookup"},{"type":"tool_reference","tool_name":"read_account"}],"cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"search again"},{"type":"tool_use","id":"call_k0","name":"search_tool","input":{"query":"select:lookup,read_account","limit":2}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_k0","content":[{"type":"tool_reference","tool_name":"lookup"},{"type":"tool_reference","tool_name":"read_account"}]},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
        (
            "no-discovery",
            r###"{"model":"","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"checking the account"},{"type":"tool_use","id":"client_k0","name":"lookup","input":{"query":"account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"client_k0","content":"account found"},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":0,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}]}"###,
        ),
    ];
    assert_eq!(observed.len(), expected.len());
    for ((name, body), (expected_name, expected_body)) in observed.iter().zip(expected) {
        assert_eq!(*name, expected_name);
        assert_eq!(body, expected_body, "K0 T parent lowering parity: {name}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            serde_json::from_str::<serde_json::Value>(expected_body).unwrap()
        );
    }
}

#[test]
fn messages_ordinary_orphan_cleanup_unchanged() {
    let mut assistant = ConversationItem::assistant("surviving assistant text");
    if let ConversationItem::Assistant(item) = &mut assistant {
        item.tool_calls.push(mk_call("unanswered-client"));
    }
    for orphan in [
        vec![assistant],
        vec![ConversationItem::tool_result(
            "unmatched-client",
            "orphan result",
        )],
    ] {
        let mut items = vec![ConversationItem::user("surviving user text")];
        let has_assistant = matches!(orphan[0], ConversationItem::Assistant(_));
        items.extend(orphan);
        items.push(ConversationItem::user("continue"));
        let mut request = ConversationRequest::from_items(items).with_model("test-model");
        request.max_output_tokens = Some(4096);
        let body = build_messages_request(&request);
        let encoded = crate::request_validation::validate_and_encode_messages_request(&body)
            .expect("K0 repaired ordinary history must still encode");
        let mut expected_items = vec![ConversationItem::user("surviving user text")];
        if has_assistant {
            expected_items.push(ConversationItem::assistant("surviving assistant text"));
        }
        expected_items.push(ConversationItem::user("continue"));
        let mut expected_request =
            ConversationRequest::from_items(expected_items).with_model("test-model");
        expected_request.max_output_tokens = Some(4096);
        let expected = build_messages_request(&expected_request);
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "K0 ordinary cleanup preserves all surviving text and removes only orphan blocks"
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(encoded.as_bytes()).unwrap(),
            serde_json::to_value(&body).unwrap()
        );
    }
}

#[test]
fn messages_surviving_duplicate_client_result_rejected() {
    let call = ConversationItem::assistant_tool_calls(vec![mk_call("client-duplicate")]);
    let result = ConversationItem::tool_result("client-duplicate", "first result");
    let mut legal = ConversationRequest::from_items(vec![
        ConversationItem::user("run the client tool"),
        call,
        result,
    ])
    .with_model("test-model");
    legal.max_output_tokens = Some(4096);
    let legal_body = build_messages_request(&legal);
    crate::request_validation::validate_and_encode_messages_request(&legal_body)
        .expect("K0 legal client pair must encode");
    let mut duplicate = legal.clone();
    duplicate.items.push(ConversationItem::tool_result(
        "client-duplicate",
        "second result",
    ));
    let body = build_messages_request(&duplicate);
    let actual = serde_json::to_value(&body).unwrap();
    let mut expected = serde_json::to_value(&legal_body).unwrap();
    expected["messages"][2]["content"] = serde_json::json!([
        {"type":"tool_result","tool_use_id":"client-duplicate","content":"first result"},
        {"type":"tool_result","tool_use_id":"client-duplicate","content":"second result","cache_control":{"type":"ephemeral"}}
    ]);
    assert_eq!(
        actual, expected,
        "K0 duplicate client result survives set-based cleanup"
    );
    assert!(
        matches!(
            crate::request_validation::validate_and_encode_messages_request(&body),
            Err(crate::request_validation::RequestValidationError::UnpairedToolResult { id }) if id == "client-duplicate"
        ),
        "K0 surviving duplicate client result must fail final pairing"
    );
}

fn uk0d_server_discovery(names: &[&str]) -> Vec<ConversationItem> {
    [
        serde_json::json!({
            "type": "server_tool_use", "id": "srvtoolu_uk0d",
            "name": "tool_search_tool_bm25", "input": {"query": "server schema"},
            "status": "completed"
        }),
        serde_json::json!({
            "type": "tool_search_tool_result", "tool_use_id": "srvtoolu_uk0d",
            "content": {"type": "tool_search_tool_search_result", "tool_references":
                names.iter().map(|name| serde_json::json!({
                    "type": "tool_reference", "tool_name": name
                })).collect::<Vec<_>>()},
            "status": "completed"
        }),
    ]
    .into_iter()
    .map(|raw| ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(raw).unwrap(),
    })
    .collect()
}

#[test]
fn messages_inactive_server_search_replays_complete_v2_with_vendor_ids() {
    let search_id = "srvtoolu_vrtx_f5";
    let native = [
        serde_json::json!({"type":"server_tool_use","id":search_id,"name":"tool_search_tool_bm25","input":{"query":"probe cluster","limit":5}}),
        serde_json::json!({"type":"tool_search_tool_result","tool_use_id":search_id,"content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"refprobe__cluster_probe"}]}}),
    ];
    let mut items = vec![ConversationItem::user("Find the cluster capability")];
    items.extend(native.into_iter().map(|raw| ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(raw).unwrap(),
    }));
    items.extend([
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "toolu_f5".into(),
            name: "refprobe__cluster_probe".into(),
            arguments: "{\"cluster\":\"vsim\",\"command\":\"version\"}".into(),
        }]),
        ConversationItem::tool_result("toolu_f5", "probe ok: cluster=vsim command=version"),
        ConversationItem::user("Use the discovered capability again"),
    ]);
    let mut tool = d2_tool("refprobe__cluster_probe");
    tool.exposure = ToolExposure::Deferred;
    let mut request = ConversationRequest::from_items(items)
        .with_model("claude-opus-5.5")
        .with_tools(vec![tool.clone()])
        .with_max_output_tokens(4096);
    request.search_admission = Some(SearchAdmission::for_row(true, &request.tools));
    let body = build_messages_request(&request);
    let encoded = crate::request_validation::validate_and_encode_messages_request(&body).unwrap();
    let wire: serde_json::Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
    assert_eq!(
        wire["messages"][1]["content"],
        serde_json::json!([
            {"type":"tool_use","id":search_id,"name":"tool_search_tool_bm25","input":{"query":"probe cluster","limit":5}}
        ])
    );
    assert_eq!(
        wire["messages"][2]["content"],
        serde_json::json!([
            {"type":"tool_result","tool_use_id":search_id,"content":[{"type":"tool_reference","tool_name":"refprobe__cluster_probe"}],"cache_control":{"type":"ephemeral"}}
        ])
    );
    assert_eq!(wire["tools"][0]["input_schema"], tool.parameters);
    assert_eq!(wire["tools"][0]["defer_loading"], true);
    let searches: Vec<_> = wire["tools"].as_array().unwrap().iter()
        .filter_map(|tool| tool["type"].as_str()).filter(|kind| kind.starts_with("tool_search_tool_")).collect();
    assert_eq!(searches, ["tool_search_tool_bm25_20251119"]);
    assert!(
        !wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["content"].as_array().unwrap())
            .any(|block| ["server_tool_use", "tool_search_tool_result"]
                .contains(&block["type"].as_str().unwrap_or_default()))
    );
    let mut half_rewrite = wire;
    half_rewrite["messages"][1]["content"][0]["type"] = "server_tool_use".into();
    let half_rewrite: crate::messages::MessagesRequest =
        serde_json::from_value(half_rewrite).unwrap();
    assert!(
        crate::request_validation::validate_and_encode_messages_request(&half_rewrite).is_err(),
        "a raw server call must not be paired with a client result"
    );
}

fn uk0d_history(
    definitions: Vec<serde_json::Value>,
    server_names: &[&str],
) -> Vec<ConversationItem> {
    let (call, output) = d2_client_pair("call_uk0d", definitions);
    let mut history = vec![
        ConversationItem::system("UK0D system"),
        ConversationItem::user("Find records"),
        ConversationItem::Discovery { item: call },
        ConversationItem::Discovery { item: output },
    ];
    if !server_names.is_empty() {
        history.extend(uk0d_server_discovery(server_names));
    }
    history.extend([
        ConversationItem::assistant("Discovery complete"),
        ConversationItem::user("Continue"),
    ]);
    history
}

fn uk0d_definition() -> serde_json::Value {
    d2_def(
        "historic__lookup",
        serde_json::json!({
            "type": "object", "properties": {
                "query": {"type": "string"}, "limit": {"type": "integer", "minimum": 1}
            }, "required": ["query"], "additionalProperties": false
        }),
    )
}

fn uk0d_request(items: Vec<ConversationItem>, tools: Vec<ToolSpec>) -> ConversationRequest {
    let mut request = ConversationRequest::from_items(items)
        .with_model("uk0d-generic")
        .with_req_id("ordinary-request-not-title")
        .with_conv_id("ordinary-conversation")
        .with_max_output_tokens(1024)
        .with_tools(tools);
    request.cache_ttl = Some("1h".into());
    request.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
    request
}

fn uk0d_encode(request: &ConversationRequest) -> (serde_json::Value, String) {
    let before = format!("{request:?}");
    let body = build_messages_request(request);
    let encoded = crate::request_validation::validate_and_encode_messages_request(&body).unwrap();
    let repeated = crate::request_validation::validate_and_encode_messages_request(
        &build_messages_request(request),
    )
    .unwrap();
    assert_eq!(encoded.as_bytes(), repeated.as_bytes());
    assert_eq!(
        format!("{request:?}"),
        before,
        "encoding must not mutate input IR"
    );
    (
        serde_json::from_slice(encoded.as_bytes()).unwrap(),
        String::from_utf8(encoded.as_bytes().to_vec()).unwrap(),
    )
}

fn uk0d_assert_messages_invariants(body: &serde_json::Value) {
    let violations = crate::conversation::outbound_lint::lint_outbound_request(
        crate::conversation::projection::Boundary::Vertex,
        body,
    );
    assert!(
        violations
            .iter()
            .all(|violation| !matches!(violation.rule, "H-11" | "H-12")),
        "Messages-boundary reference/deferred invariants: {violations:?}"
    );
    assert!(body.get("tools").is_none_or(|tools| {
        let tools = tools.as_array().unwrap();
        tools.is_empty()
            || tools
                .iter()
                .any(|tool| tool.get("defer_loading") != Some(&serde_json::json!(true)))
    }));
}

#[test]
fn uk0d_no_surface_history_uses_summary_only_replay() {
    use crate::SearchAdmission;
    let client = uk0d_history(vec![uk0d_definition()], &[]);
    let backed = uk0d_history(vec![uk0d_definition()], &["historic__lookup"]);
    let mut mixed = backed.clone();
    let at = mixed.len() - 1;
    mixed.splice(
        at..at,
        [
            ConversationItem::assistant_tool_calls(vec![mk_call("call_uk0d_ordinary")]),
            ConversationItem::tool_result("call_uk0d_ordinary", "ordinary result survives"),
        ],
    );
    let namespaces = uk0d_history(
        ["north", "south"]
            .into_iter()
            .map(|namespace| {
                serde_json::json!({
                    "type": "namespace", "name": namespace,
                    "tools": [d2_def("lookup", serde_json::json!({
                        "type": "object", "properties": {"query": {"type": "string"}},
                        "required": ["query"], "additionalProperties": false
                    }))]
                })
            })
            .collect(),
        &["north__lookup", "south__lookup"],
    );
    let mut server_only = vec![
        ConversationItem::system("UK0D system"),
        ConversationItem::user("Find records"),
    ];
    server_only.extend(uk0d_server_discovery(&["historic__lookup"]));
    server_only.extend([
        ConversationItem::assistant("Discovery complete"),
        ConversationItem::user("Continue"),
    ]);
    let no_discovery = server_only
        .iter()
        .filter(|item| item.discovery().is_none())
        .cloned()
        .collect();
    let mut bounded = client.clone();
    bounded[2] = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(serde_json::json!({
            "type": "tool_search_call", "id": "tsc_call_uk0d", "call_id": "call_uk0d",
            "execution": "client", "status": "completed",
            "arguments": {"query": "long query ".repeat(1000)}
        }))
        .unwrap(),
    };
    let cases = vec![
        ("client", client, None),
        ("server-backed-by-output", backed.clone(), None),
        ("mixed-with-ordinary-pair", mixed, None),
        ("qualified-namespaces", namespaces, None),
        ("server-pair-without-definitions", server_only, None),
        ("no-discovery", no_discovery, None),
        ("bounded-query", bounded, None),
        (
            "F1-skipped-mcp-member",
            backed.clone(),
            Some(vec!["mcp_toolset".into()]),
        ),
        (
            "F1-unknown-member",
            backed,
            Some(vec!["unknown_uk0d_member".into()]),
        ),
    ];
    for (case, history, server_tools) in cases {
        for admission in [
            None,
            Some(SearchAdmission {
                supports_search_tool: false,
                has_searchable_tools: false,
            }),
            Some(SearchAdmission {
                supports_search_tool: true,
                has_searchable_tools: false,
            }),
        ] {
            let mut request = uk0d_request(history.clone(), Vec::new());
            request.search_admission = admission;
            request.server_tools = server_tools.clone();
            let (actual, raw) = uk0d_encode(&request);
            assert!(
                actual.get("tools").is_none(),
                "UK0D no current surface must omit /tools: {case}, {admission:?}: {raw}"
            );
            let expected_summaries: Vec<_> = history
                .iter()
                .filter_map(ConversationItem::discovery)
                .map(ToolSearchItem::text_summary)
                .collect();
            let mut textual = request.clone();
            textual.items = history
                .iter()
                .map(|item| match item {
                    ConversationItem::Discovery { item } => {
                        ConversationItem::assistant(item.text_summary())
                    }
                    other => other.clone(),
                })
                .collect();
            let (expected, expected_raw) = uk0d_encode(&textual);
            assert_eq!(
                actual, expected,
                "one ordered bounded summary per retained Discovery: {case}"
            );
            assert_eq!(raw, expected_raw, "full encoded summary-only body: {case}");
            let blocks: Vec<_> = actual["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|message| message["content"].as_array().unwrap())
                .collect();
            let summaries: Vec<_> = blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .filter(|text| text.starts_with("[tool_search"))
                .collect();
            assert_eq!(
                summaries, expected_summaries,
                "summary order and query survival: {case}"
            );
            for block in &blocks {
                if block["type"] == "tool_use" {
                    assert_eq!(
                        block["id"], "call_uk0d_ordinary",
                        "no active Discovery call: {case}"
                    );
                }
                if block["type"] == "tool_result" {
                    assert_eq!(
                        block["tool_use_id"], "call_uk0d_ordinary",
                        "no active Discovery output: {case}"
                    );
                }
                assert_ne!(block["type"], "tool_reference");
            }
            if case == "mixed-with-ordinary-pair" {
                assert!(blocks.iter().any(
                    |block| block["type"] == "tool_use" && block["id"] == "call_uk0d_ordinary"
                ));
                assert!(blocks.iter().any(|block| block["type"] == "tool_result"
                    && block["content"] == "ordinary result survives"));
            }
            if case == "server-pair-without-definitions" {
                assert_eq!(
                    summaries,
                    [
                        "[tool_search] \"server schema\"",
                        "[tool_search results] 1 tool"
                    ]
                );
            }
            uk0d_assert_messages_invariants(&actual);
        }
    }
}

#[test]
fn uk0d_tool_bearing_requests_preserve_deferred_contract() {
    use crate::SearchAdmission;
    use serde_json::json;
    let admitted = Some(SearchAdmission {
        supports_search_tool: true,
        has_searchable_tools: true,
    });
    let unadmitted = Some(SearchAdmission {
        supports_search_tool: false,
        has_searchable_tools: true,
    });
    let mut withheld_z = d2_tool("base_z");
    withheld_z.exposure = ToolExposure::Deferred;
    let mut withheld_a = d2_tool("base_a");
    withheld_a.exposure = ToolExposure::Deferred;
    let eager_z = json!({"name":"base_z","description":"the base_z tool","input_schema":{"type":"object","properties":{}}});
    let eager_a = json!({"name":"base_a","description":"the base_a tool","input_schema":{"type":"object","properties":{}},"cache_control":{"type":"ephemeral"}});
    let mut cached_z = eager_z.clone();
    cached_z["cache_control"] = json!({"type":"ephemeral"});
    let mut deferred_z = eager_z.clone();
    deferred_z["defer_loading"] = json!(true);
    let mut deferred_a = eager_a.clone();
    deferred_a["defer_loading"] = json!(true);
    let placeholder = json!({
        "name":"DeferredToolPlaceholder",
        "description":"Reserved placeholder that keeps deferred tool loading active; never call this tool.",
        "input_schema":{"type":"object","properties":{}},"defer_loading":true
    });
    let historical = json!({
        "name":"historic__lookup","description":"look things up with historic__lookup",
        "input_schema":{"type":"object","properties":{
            "query":{"type":"string"},"limit":{"type":"integer","minimum":1}
        },"required":["query"],"additionalProperties":false},"defer_loading":true
    });
    let bm25 = json!({"type":"tool_search_tool_bm25_20251119","name":"tool_search_tool_bm25"});
    let web_fetch = json!({"type":"web_fetch_20260309","name":"web_fetch"});
    let cases = vec![
        (
            "admitted-all-deferred",
            vec![withheld_z.clone(), withheld_a.clone()],
            admitted,
            None,
            vec![
                deferred_z,
                deferred_a.clone(),
                placeholder.clone(),
                historical.clone(),
                bm25.clone(),
            ],
        ),
        (
            "admitted-mixed",
            vec![d2_tool("base_z"), withheld_a.clone()],
            admitted,
            None,
            vec![
                eager_z.clone(),
                deferred_a,
                placeholder.clone(),
                historical.clone(),
                bm25.clone(),
            ],
        ),
        (
            "false-admission-clients",
            vec![withheld_z.clone(), withheld_a.clone()],
            unadmitted,
            None,
            vec![eager_z.clone(), eager_a.clone(), historical.clone()],
        ),
        (
            "absent-admission-clients",
            vec![withheld_z, withheld_a],
            None,
            None,
            vec![eager_z, eager_a, historical.clone()],
        ),
        (
            "carrier-absent-preset",
            vec![d2_tool("base_z")],
            admitted,
            None,
            vec![
                cached_z.clone(),
                placeholder.clone(),
                historical.clone(),
                bm25.clone(),
            ],
        ),
        (
            "server-only",
            Vec::new(),
            unadmitted,
            Some(vec!["web_fetch_20260309".into()]),
            vec![historical.clone(), web_fetch.clone()],
        ),
        (
            "server-emission-skips",
            Vec::new(),
            unadmitted,
            Some(vec![
                "unknown_uk0d_member".into(),
                "mcp_toolset".into(),
                "web_fetch_20260309".into(),
            ]),
            vec![historical.clone(), web_fetch],
        ),
        (
            "preserved-admission-empty-static",
            Vec::new(),
            admitted,
            None,
            vec![placeholder.clone(), historical.clone(), bm25.clone()],
        ),
        (
            "explicit-bm25-not-duplicated",
            vec![d2_tool("base_z")],
            admitted,
            Some(vec!["tool_search_tool_bm25_20251119".into()]),
            vec![cached_z, placeholder, historical, bm25],
        ),
    ];
    // These complete expected bodies are independent of the D2 builder.
    let messages = json!([
        {"role":"user","content":[{"type":"text","text":"Find records"}]},
        {"role":"assistant","content":[
            {"type":"text","text":"[tool_search] \"shipping ETA by order ID\""},
            {"type":"text","text":"[tool_search results] 1 tool"},
            {"type":"tool_use","id":"srvtoolu_uk0d","name":"tool_search_tool_bm25","input":{"query":"server schema"}}
        ]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"srvtoolu_uk0d",
            "content":[{"type":"tool_reference","tool_name":"historic__lookup"}],"cache_control":{"type":"ephemeral"}}]},
        {"role":"assistant","content":[{"type":"text","text":"Discovery complete"}]},
        {"role":"user","content":[{"type":"text","text":"Continue","cache_control":{"type":"ephemeral"}}]}
    ]);
    for (case, tools, admission, server_tools, expected_tools) in cases {
        let mut request = uk0d_request(
            uk0d_history(vec![uk0d_definition()], &["historic__lookup"]),
            tools,
        );
        request.search_admission = admission;
        request.server_tools = server_tools;
        let (actual, raw) = uk0d_encode(&request);
        let expected = json!({
            "model":"uk0d-generic", "messages":messages, "max_tokens":1024,
            "system":[{"type":"text","text":"UK0D system","cache_control":{"type":"ephemeral","ttl":"1h"}}],
            "tools":expected_tools
        });
        assert_eq!(
            actual, expected,
            "UK0D full tool-bearing parent body: {case}"
        );
        let expected: crate::messages::MessagesRequest = serde_json::from_value(expected).unwrap();
        assert_eq!(
            raw,
            serde_json::to_string(&expected).unwrap(),
            "encoded parent bytes: {case}"
        );
        assert_eq!(request.search_admission, admission);
        uk0d_assert_messages_invariants(&actual);
    }
    let request = uk0d_request(
        vec![
            ConversationItem::system("UK0D system"),
            ConversationItem::user("Find records"),
            ConversationItem::assistant("Discovery complete"),
            ConversationItem::user("Continue"),
        ],
        Vec::new(),
    );
    let (actual, raw) = uk0d_encode(&request);
    let expected = json!({
        "model":"uk0d-generic", "max_tokens":1024,
        "system":[{"type":"text","text":"UK0D system","cache_control":{"type":"ephemeral","ttl":"1h"}}],
        "messages":[
            {"role":"user","content":[{"type":"text","text":"Find records","cache_control":{"type":"ephemeral"}}]},
            {"role":"assistant","content":[{"type":"text","text":"Discovery complete"}]},
            {"role":"user","content":[{"type":"text","text":"Continue","cache_control":{"type":"ephemeral"}}]}
        ]
    });
    assert_eq!(actual, expected, "no-Discovery title stays byte-identical");
    let expected: crate::messages::MessagesRequest = serde_json::from_value(expected).unwrap();
    assert_eq!(raw, serde_json::to_string(&expected).unwrap());
    uk0d_assert_messages_invariants(&actual);
}

use super::native_search_history as k2_native;
use super::projection as k2_projection;

struct K2MessagesFixture {
    request: ConversationRequest,
    record: k2_native::NativeSearchHistoryV1,
    source: k2_native::NativeSource,
    ledger: k2_native::NativeLedger,
    identity: k2_native::NativeIdentityExtension,
    blobs: std::collections::BTreeMap<String, std::sync::Arc<[u8]>>,
    domain: k2_projection::NativeReplayDomain,
}

fn k2_put(
    blobs: &mut std::collections::BTreeMap<String, std::sync::Arc<[u8]>>,
    kind: &str,
    value: serde_json::Value,
) -> k2_native::NativeBlobRef {
    let bytes = serde_json::to_vec(&value).unwrap();
    let reference = k2_native::NativeBlobRef {
        kind: kind.into(),
        byte_len: bytes.len() as u64,
        digest: k2_projection::native_content_digest(&bytes),
    };
    blobs.insert(reference.digest.clone(), bytes.into());
    reference
}

fn k2_messages_fixture(call: serde_json::Value, result: serde_json::Value) -> K2MessagesFixture {
    use k2_native::*;
    use serde_json::json;
    let tools = vec![ToolSpec {
        name: "alpha__lookup".into(),
        description: Some("Exact native backing".into()),
        parameters: json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}),
        exposure: ToolExposure::Deferred,

        namespace: None,
    }];
    let schema_bytes: std::sync::Arc<[u8]> =
        serde_json::to_vec(&tools[0].parameters).unwrap().into();
    let current = NativeEligibleInputs::checked(
        vec![
            NativeEligibleEntry::checked(
                0,
                NativeNamespaceKind::Mcp,
                "alpha".into(),
                "lookup".into(),
                tools[0].clone(),
                schema_bytes.clone(),
                k2_projection::native_content_digest(&schema_bytes),
            )
            .unwrap(),
        ],
        1,
    )
    .unwrap();
    let raw = [call, result];
    let items = vec![
        ConversationItem::user("Find exact records"),
        ConversationItem::Discovery {
            item: super::tool_search::ToolSearchItem::from_wire(raw[0].clone()).unwrap(),
        },
        ConversationItem::assistant("between native blocks"),
        ConversationItem::Discovery {
            item: super::tool_search::ToolSearchItem::from_wire(raw[1].clone()).unwrap(),
        },
        ConversationItem::user("Continue with records"),
    ];
    let request = ConversationRequest {
        items,
        model: Some("k2-native".into()),
        max_output_tokens: Some(1024),
        tools,
        native_eligible_inputs: Some(std::sync::Arc::new(current)),
        search_admission: Some(crate::SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        }),
        ..Default::default()
    };
    let mut blobs = std::collections::BTreeMap::new();
    let origin = k2_put(
        &mut blobs,
        "producing_binding",
        json!({"request":"k2-A","generation":17,"origin":{"status":"Unknown"}}),
    );
    let schema = k2_put(
        &mut blobs,
        "eligible_schema",
        request.tools[0].parameters.clone(),
    );
    let eligible = k2_put(
        &mut blobs,
        "eligible_snapshot",
        serde_json::to_value(NativeEligibleSnapshot {
            version: 1,
            namespace_kind: NativeNamespaceKind::Mcp,
            qualified_namespace: "alpha".into(),
            child_name: "lookup".into(),
            schema,
            binding: origin.clone(),
        })
        .unwrap(),
    );
    let coordinates = |occurrence: u64| NativeSourceCoordinate {
        lineage: "k2-lineage".into(),
        producing_binding: "k2-A".into(),
        turn: 1,
        item: if occurrence == 0 { 1 } else { 3 },
        response: 0,
        block: occurrence,
        submember: None,
        occurrence,
    };
    let blocks = raw
        .iter()
        .enumerate()
        .map(|(index, block)| NativeRawBlock {
            coordinates: coordinates(index as u64),
            wire_index: index as u32,
            arrival_ordinal: index as u64,
            block: k2_put(&mut blobs, "raw_block", block.clone()),
            partial: None,
            state: NativeBlockState::ClosedFaithful,
            eligible_ref: None,
            eligible_unavailable: None,
        })
        .collect();
    let references = native_candidate_references(&raw[1]).unwrap_or_default();
    let links: Vec<_> = references
        .iter()
        .enumerate()
        .map(|(index, _)| {
            let mut source = coordinates(1);
            source.submember = Some(index as u64);
            NativeEligibleMemberLink {
                source,
                identity: NativeEligibleMemberIdentity::Backed {
                    eligible_ref: eligible.clone(),
                },
            }
        })
        .collect();
    let source = NativeSource {
        schema_version: 2,
        lineage: "k2-lineage".into(),
        source_revision: 3,
        producing_bindings: vec![NativeProducingBinding {
            request: "k2-A".into(),
            generation: Some(17),
            origin: json!({"status":"Unknown"}),
            receipt: None,
            origin_ref: origin.clone(),
        }],
        responses: vec![NativeResponseBoundary {
            occurrence: 0,
            request: "k2-A".into(),
            lease: 1,
            attempt: 1,
            continuation: 0,
            provider_response_id: Some(json!("msg_k2")),
            source_stop_reason: Some("end_turn".into()),
            block_start: 0,
            block_end: 2,
            stream_complete: true,
            status: NativeResponseStatus::Accepted,
        }],
        ordered_blocks: blocks,
        eligible_snapshots: vec![eligible],
        older_sources: Vec::new(),
    };
    let source_ref = k2_put(
        &mut blobs,
        "source",
        serde_json::to_value(NativeSourceV2::from_parts(source.clone(), links.clone())).unwrap(),
    );
    let active_ref = k2_put(
        &mut blobs,
        "active",
        serde_json::to_value(NativeActive::default()).unwrap(),
    );
    let group = NativeGroupRecord {
        key: "k2-pair".into(),
        family: "Messages".into(),
        execution: "server".into(),
        origin_ref: origin,
        validated_join: raw[0]
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        keyless_server_fifo: false,
        members: vec![coordinates(0), coordinates(1)],
        duplicate_observations: Vec::new(),
        state: "Completed".into(),
    };
    let mut ledger = NativeLedger {
        source_digest: source_ref.digest.clone(),
        active_digest: active_ref.digest.clone(),
        groups: vec![group],
        ..Default::default()
    };
    ledger
        .lifecycle
        .groups
        .insert("k2-pair".into(), "Completed".into());
    ledger.accounting = [1u64, 3]
        .into_iter()
        .enumerate()
        .map(|(occurrence, index)| NativeViewLink {
            source: coordinates(occurrence as u64),
            source_digest: source_ref.digest.clone(),
            view_item: Some(index),
            view_digest: Some(k2_projection::native_content_digest(
                &serde_json::to_vec(&request.items[index as usize]).unwrap(),
            )),
            role: "Discovery".into(),
            source_subrange: None,
        })
        .collect();
    let reference_accounting: Vec<_> = links
        .iter()
        .map(|link| NativeEligibleMemberAccounting {
            source: link.source.clone(),
            source_digest: source_ref.digest.clone(),
        })
        .collect();
    let ledger_ref = k2_put(
        &mut blobs,
        "ledger",
        serde_json::to_value(NativeLedgerV2::from_parts(
            ledger.clone(),
            reference_accounting.clone(),
        ))
        .unwrap(),
    );
    let history_boundary = NativeHistoryBoundary {
        items: request.items.len() as u64,
        digest: k2_projection::native_content_digest(&serde_json::to_vec(&request.items).unwrap()),
    };
    let record = NativeSearchHistoryV1 {
        schema_version: 2,
        policy_revision: 1,
        reader_floor: 2,
        limits_revision: 1,
        lineage: NativeLineage {
            id: "k2-lineage".into(),
            source_revision: 3,
            source_digest: source_ref.digest.clone(),
        },
        generation: 5,
        high_water: 7,
        source: source_ref,
        active: active_ref,
        ledger: ledger_ref,
        history_boundary,
        exchange_snapshot: None,
        previous_checkpoint: None,
        capacity: Default::default(),
    };
    let domain = k2_projection::NativeReplayDomain {
        backend: crate::ApiBackend::Messages,
        dialect: k2_projection::NativeReplayDialect::Messages,
        model: "k2-native".into(),
        row: "k2-native".into(),
        provider: "offline".into(),
        deployment: "loopback".into(),
        deployment_revision: "1".into(),
        endpoint: "http://127.0.0.1/messages".into(),
        principal: "nonsecret-fixture".into(),
    };
    K2MessagesFixture {
        request,
        record,
        source,
        ledger,
        blobs,
        domain,
        identity: NativeIdentityExtension::Revision2 {
            eligible_member_links: links,
            eligible_member_accounting: reference_accounting,
        },
    }
}

impl K2MessagesFixture {
    fn core(
        &self,
        qualified: bool,
    ) -> Result<k2_native::NativeHistoryCore, k2_native::NativeHistoryRefusal> {
        use k2_native::*;
        use k2_projection::*;
        let selected: Vec<_> = self
            .source
            .ordered_blocks
            .iter()
            .map(|block| block.coordinates.clone())
            .collect();
        let authorship = self
            .source
            .ordered_blocks
            .iter()
            .map(|block| (block.coordinates.occurrence, NativeIdAuthorship::Provider))
            .collect();
        let target = TargetRoute::new(
            crate::ApiBackend::Messages,
            Boundary::Vertex,
            self.request.search_admission.unwrap(),
        );
        let result: serde_json::Value =
            serde_json::from_slice(&self.blobs[&self.source.ordered_blocks[1].block.digest])
                .unwrap();
        let shape = NativeReplayShape {
            family: NativeReplayFamily::MessagesServer,
            keyless_server: false,
            output_id_present: false,
            completed: true,
            result_error: result
                .pointer("/content/type")
                .and_then(serde_json::Value::as_str)
                == Some("tool_search_tool_result_error"),
            referenced_members: native_candidate_references(&result)
                .unwrap_or_default()
                .len() as u64,
        };
        prepare_native_history_core(
            &NativePureHistory {
                record: &self.record,
                source: &self.source,
                ledger: &self.ledger,
                identity: &self.identity,
                blobs: &self.blobs,
                authorship: &authorship,
            },
            &NativeProjectionInputs {
                messages_replay_declarations: &crate::conversation::native_search_history::NativeMessagesReplayDeclarations::for_request(&self.request, &target),
                target_model_id: "k2-native",
                target: &target,
                tools: &self.request.tools,
                current: self.request.native_eligible_inputs.as_deref(),
                selected: &selected,
                origin_domains: &Default::default(),
                pending: &Default::default(),
                prior_f: None,
            },
            |_| {
                (
                    DiscoveryOrigin {
                        boundary: Boundary::Vertex,
                        owner_model_id: qualified.then(|| "k2-native".into()),
                    },
                    NativeQualification {
                        source: qualified.then(|| self.domain.clone()),
                        target: Some(self.domain.clone()),
                        request: Some(self.domain.clone()),
                        original_admission: self.request.search_admission.unwrap(),
                        shape: shape.clone(),
                        receipt: qualified.then(|| NativeShapeReceipt {
                            target: self.domain.clone(),
                            shape: shape.clone(),
                            receipt_id: "K2-offline-shape-only".into(),
                        }),
                        intact_membership: true,
                        current_backing: true,
                        faithful_identity: true,
                    },
                )
            },
        )
    }

    fn context(&self) -> k2_native::NativeHistoryRequestContext {
        use k2_native::*;
        NativeHistoryRequestContext::captured(
            NativeHistoryRequirement::Selected,
            NativeHistoryCapture {
                history: self.record.history_boundary.clone(),
                history_revision: 11,
                lineage: self.record.lineage.clone(),
                native_generation: 5,
                high_water: 7,
                projection_revision: 0,
                strict_append_sequence: 13,
                binding_generation: 17,
                install_generation: 19,
                issued_request: "k2-A".into(),
                target: self.domain.clone(),
                execution: NativeHistoryExecution::Server,
                original_admission: self.request.search_admission.unwrap(),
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
    fn projected_request(&self, core: &k2_native::NativeHistoryCore) -> ConversationRequest {
        let mut request = self.request.clone();
        for member in &core.decision.members {
            let link = self
                .ledger
                .accounting
                .iter()
                .find(|link| link.source == member.source)
                .unwrap();
            let index = link.view_item.unwrap() as usize;
            request.items[index] = match (&member.raw, &member.neutral) {
                (Some(raw), None) => ConversationItem::Discovery {
                    item: super::tool_search::ToolSearchItem::from_wire(raw.clone()).unwrap(),
                },
                (None, Some(neutral)) => ConversationItem::assistant(neutral.text.clone()),
                _ => panic!("fixture requires one retained completed member"),
            };
        }
        request.native_history = Some(crate::request_validation::NativeHistoryRequest::new(
            self.context(),
            None,
        ));
        request
    }

    fn plan(
        &self,
        request: &ConversationRequest,
        core: k2_native::NativeHistoryCore,
        carrier: k2_native::NativeFinalCarrier,
    ) -> Result<k2_native::NativeHistoryPlan, k2_native::NativePlanRefusal> {
        use k2_native::*;
        let mut blobs = self.blobs.clone();
        let declarations: Vec<serde_json::Value> =
            serde_json::from_slice(carrier.declarations().unwrap()).unwrap();
        let binding = self.source.producing_bindings[0].origin_ref.clone();
        let identities = declarations
            .iter()
            .enumerate()
            .filter_map(|(index, declaration)| {
                let schema_value = declaration.get("input_schema")?;
                let name = declaration.get("name").unwrap().as_str().unwrap();
                let (namespace_kind, namespace, child) = match name.split_once("__") {
                    Some((namespace, child)) => (NativeNamespaceKind::Mcp, namespace, child),
                    None => (NativeNamespaceKind::GrokBuild, "grok_build", name),
                };
                let schema = k2_put(&mut blobs, "eligible_schema", schema_value.clone());
                let provenance = k2_put(
                    &mut blobs,
                    "eligible_snapshot",
                    serde_json::to_value(NativeEligibleSnapshot {
                        version: 1,
                        namespace_kind,
                        qualified_namespace: namespace.into(),
                        child_name: child.into(),
                        schema: schema.clone(),
                        binding: binding.clone(),
                    })
                    .unwrap(),
                );
                Some(NativeDeclarationIdentity {
                    declaration_index: index as u64,
                    child_index: None,
                    namespace_kind,
                    qualified_namespace: namespace.into(),
                    child_name: child.into(),
                    declaration: declaration.clone(),
                    schema_bytes: blobs[&schema.digest].clone(),
                    schema,
                    provenance_bytes: blobs[&provenance.digest].clone(),
                    provenance,
                    binding_bytes: Some(blobs[&binding.digest].clone()),
                })
            })
            .collect();
        let finalization =
            NativeFinalizationEvidence::checked_native_messages(request, &core, carrier.clone())?;
        NativeHistoryPlan::checked_finalized(
            self.context(),
            NativeHistoryPlanInput {
                record: self.record.clone(),
                input_history_bytes: serde_json::to_vec(&self.request.items).unwrap().into(),
                ledger_bytes: self.blobs[&self.record.ledger.digest].clone(),
                lowering_request: request,
                post_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                carrier,
                identities,
                qualification: core.accounting.qualification.clone(),
                core,
            },
            finalization,
        )?
        .send_only()
    }
}

fn k2_native_blocks(body: &serde_json::Value) -> Vec<serde_json::Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .filter(|block| {
            matches!(
                block["type"].as_str(),
                Some("server_tool_use" | "tool_search_tool_result")
            )
        })
        .cloned()
        .collect()
}

#[test]
fn messages_native_pair_replays_unchanged() {
    use k2_native::*;
    use serde_json::json;
    let contents = [
        json!({"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"alpha__lookup"}]}),
        json!({"type":"tool_search_tool_search_result","tool_references":[]}),
        json!({"type":"tool_search_tool_result_error","error_code":"too_many_requests"}),
    ];
    for caller in [
        None,
        Some(json!({"type":"direct","retained":"exact caller object"})),
    ] {
        for content in &contents {
            let mut call = json!({"type":"server_tool_use","id":"opaque-native-α","name":"tool_search_tool_regex","input":{"query":"exact\nα\\query"}});
            if let Some(caller) = &caller {
                call["caller"] = caller.clone();
            }
            let result = json!({"type":"tool_search_tool_result","tool_use_id":"opaque-native-α","content":content});
            let fixture = k2_messages_fixture(call.clone(), result.clone());
            let core = fixture.core(true).unwrap();
            assert_eq!(
                core.decision.groups[0].action,
                k2_projection::NativeHistoryAction::Keep
            );
            let mut request = fixture.projected_request(&core);
            let lowered = build_messages_request(&request);
            let encoded =
                crate::request_validation::validate_and_encode_messages_request(&lowered).unwrap();
            let body: serde_json::Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
            assert_eq!(
                k2_native_blocks(&body),
                vec![call.clone(), result.clone()],
                "authorized native blocks must not be retyped, summarized, expanded or minted"
            );
            assert_eq!(body["messages"].as_array().unwrap().len(), 3);
            assert_eq!(
                body["messages"][1],
                json!({"role":"assistant","content":[call,{"type":"text","text":"between native blocks"},result]})
            );
            let carrier = NativeFinalCarrier::capture(encoded.as_bytes().to_vec().into()).unwrap();
            let plan = fixture.plan(&request, core, carrier.clone()).unwrap();
            let context = fixture.context();
            request.native_history = Some(crate::request_validation::NativeHistoryRequest::new(
                context.clone(),
                Some(plan.clone()),
            ));
            assert_eq!(
                crate::request_validation::check_native_history_request(
                    &request,
                    &context,
                    Some(&plan)
                ),
                Ok(())
            );
            assert_eq!(
                crate::request_validation::validate_native_messages_send(
                    &context,
                    Some(&plan),
                    &carrier,
                    Some(&carrier)
                ),
                Ok(NativeHistoryReady::SendOnly)
            );
            assert_eq!(
                serde_json::to_vec(&build_messages_request(&request)).unwrap(),
                encoded.as_bytes()
            );
        }
    }
}

#[test]
fn messages_replay_preserves_identity_and_rejects_bad_joins() {
    use k2_native::*;
    use serde_json::json;
    let call = json!({"type":"server_tool_use","id":"srvtoolu_identity","name":"tool_search_tool_regex","input":{"query":"identity"}});
    let result = json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_identity","content":{"type":"tool_search_tool_search_result","tool_references":[]}});
    let fixture = k2_messages_fixture(call.clone(), result.clone());
    let core = fixture.core(true).unwrap();
    let request = fixture.projected_request(&core);
    let encoded = crate::request_validation::validate_and_encode_messages_request(
        &build_messages_request(&request),
    )
    .unwrap();
    let body: serde_json::Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
    assert_eq!(
        k2_native_blocks(&body),
        vec![call.clone(), result.clone()],
        "only genuine server-id joins may be replayed"
    );
    let carrier = NativeFinalCarrier::capture(encoded.as_bytes().to_vec().into()).unwrap();
    let plan = fixture.plan(&request, core, carrier.clone()).unwrap();
    let context = fixture.context();
    assert_eq!(
        crate::request_validation::validate_native_messages_send(&context, None, &carrier, None),
        Err(NativePlanRefusal::MissingPlan)
    );
    let mut foreign = context.capture().clone();
    foreign.target.row = "foreign-row".into();
    let foreign = NativeHistoryRequestContext::captured(
        NativeHistoryRequirement::Selected,
        foreign,
        NativeHistoryWriteAuthority::SendOnly,
    );
    assert_eq!(
        crate::request_validation::check_native_history_request(&request, &foreign, Some(&plan)),
        Err(NativePlanRefusal::StaleContext)
    );
    assert_eq!(
        crate::request_validation::validate_native_messages_send(
            &foreign,
            Some(&plan),
            &carrier,
            Some(&carrier)
        ),
        Err(NativePlanRefusal::StaleContext)
    );
    let unproven = fixture.core(false).unwrap();
    assert!(
        unproven
            .decision
            .groups
            .iter()
            .all(|group| group.action != k2_projection::NativeHistoryAction::Keep)
    );
    let unproven = fixture.projected_request(&unproven);
    let unproven = serde_json::to_value(build_messages_request(&unproven)).unwrap();
    assert!(k2_native_blocks(&unproven).is_empty());
    let inactive = serde_json::to_value(build_messages_request(&fixture.request)).unwrap();
    assert!(
        k2_native_blocks(&inactive).is_empty(),
        "a srvtoolu prefix is not authority"
    );
    for (bad_call, bad_result) in [
        (call.clone(), {
            let mut value = result.clone();
            value.as_object_mut().unwrap().remove("tool_use_id");
            value
        }),
        (call.clone(), {
            let mut value = result.clone();
            value["tool_use_id"] = json!(7);
            value
        }),
        (
            {
                let mut value = call.clone();
                value["id"] = json!(false);
                value
            },
            result.clone(),
        ),
        (call.clone(), {
            let mut value = result.clone();
            value["tool_use_id"] = json!("foreign");
            value
        }),
        (call.clone(), {
            let mut value = result.clone();
            value["tool_use_id"] = json!("foreign");
            value["id"] = call["id"].clone();
            value
        }),
    ] {
        let malformed = k2_messages_fixture(bad_call, bad_result);
        assert!(
            malformed.core(true).is_err(),
            "unsafe or conflicting native membership must refuse, not KEEP"
        );
    }
    let mut server_answer = serde_json::to_value(build_messages_request(&request)).unwrap();
    server_answer["messages"][2]["content"] = json!([{"type":"tool_result","tool_use_id":"srvtoolu_identity","content":"not a client result"}]);
    let server_answer: crate::messages::MessagesRequest =
        serde_json::from_value(server_answer).unwrap();
    assert!(
        crate::request_validation::validate_and_encode_messages_request(&server_answer).is_err(),
        "a server id must never receive a user client answer"
    );
    let mut wrong_join = request.clone();
    let mut wrong_result = result;
    wrong_result["tool_use_id"] = json!("foreign");
    wrong_join.items[3] = ConversationItem::Discovery {
        item: super::tool_search::ToolSearchItem::from_wire(wrong_result).unwrap(),
    };
    let wrong_join = serde_json::to_value(build_messages_request(&wrong_join)).unwrap();
    assert!(
        k2_native_blocks(&wrong_join).is_empty(),
        "native result joins are validated across the full retained body"
    );
}

fn u8_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {"query": {"type": "string"}},
        "required": ["query"],
        "additionalProperties": false
    })
}

fn u8_bind(fixture: &mut K2MessagesFixture, tools: Vec<ToolSpec>) {
    use k2_native::*;
    let entries: Vec<_> = tools
        .iter()
        .enumerate()
        .map(|(position, tool)| {
            let schema_bytes: std::sync::Arc<[u8]> =
                serde_json::to_vec(&tool.parameters).unwrap().into();
            let digest = k2_projection::native_content_digest(&schema_bytes);
            let (namespace, child) = tool.name.split_once("__").unwrap();
            NativeEligibleEntry::checked(
                position,
                NativeNamespaceKind::Mcp,
                namespace.into(),
                child.into(),
                tool.clone(),
                schema_bytes,
                digest,
            )
            .unwrap()
        })
        .collect();
    let count = tools.len();
    fixture.request.tools = tools;
    fixture.request.native_eligible_inputs = Some(std::sync::Arc::new(
        NativeEligibleInputs::checked(entries, count).unwrap(),
    ));
}

fn u8_backed_fixture(children: &[&str]) -> K2MessagesFixture {
    use k2_native::*;
    use serde_json::json;
    let schema = u8_schema();
    let tools: Vec<ToolSpec> = children
        .iter()
        .map(|child| ToolSpec {
            namespace: None,
            name: format!("alpha__{child}"),
            description: Some("Exact native backing".into()),
            parameters: schema.clone(),
            exposure: ToolExposure::Immediate,
        })
        .collect();
    let references: Vec<_> = children
        .iter()
        .map(|child| json!({"type": "tool_reference", "tool_name": format!("alpha__{child}")}))
        .collect();
    let call = json!({
        "type": "server_tool_use",
        "id": "srvtoolu_u8",
        "name": "tool_search_tool_regex",
        "input": {"query": "records"}
    });
    let result = json!({
        "type": "tool_search_tool_result",
        "tool_use_id": "srvtoolu_u8",
        "content": {
            "type": "tool_search_tool_search_result",
            "tool_references": references
        }
    });
    let mut fixture = k2_messages_fixture(call, result);
    let mut blobs = fixture.blobs.clone();
    let origin = fixture.source.producing_bindings[0].origin_ref.clone();
    let mut snapshots = Vec::new();
    let links: Vec<_> = children
        .iter()
        .enumerate()
        .map(|(index, child)| {
            let schema_ref = k2_put(&mut blobs, "eligible_schema", schema.clone());
            let eligible = k2_put(
                &mut blobs,
                "eligible_snapshot",
                serde_json::to_value(NativeEligibleSnapshot {
                    version: 1,
                    namespace_kind: NativeNamespaceKind::Mcp,
                    qualified_namespace: "alpha".into(),
                    child_name: (*child).into(),
                    schema: schema_ref,
                    binding: origin.clone(),
                })
                .unwrap(),
            );
            snapshots.push(eligible.clone());
            let mut source = fixture.source.ordered_blocks[1].coordinates.clone();
            source.submember = Some(index as u64);
            NativeEligibleMemberLink {
                source,
                identity: NativeEligibleMemberIdentity::Backed {
                    eligible_ref: eligible,
                },
            }
        })
        .collect();
    fixture.source.eligible_snapshots = snapshots;
    let reference_accounting: Vec<_> = links
        .iter()
        .map(|link| NativeEligibleMemberAccounting {
            source: link.source.clone(),
            source_digest: fixture.ledger.accounting[0].source_digest.clone(),
        })
        .collect();
    fixture.identity = NativeIdentityExtension::Revision2 {
        eligible_member_links: links.clone(),
        eligible_member_accounting: reference_accounting.clone(),
    };
    let source_ref = k2_put(
        &mut blobs,
        "source",
        serde_json::to_value(NativeSourceV2::from_parts(fixture.source.clone(), links)).unwrap(),
    );
    fixture.record.lineage.source_digest = source_ref.digest.clone();
    fixture.record.source = source_ref.clone();
    fixture.ledger.source_digest = source_ref.digest.clone();
    let ledger_ref = k2_put(
        &mut blobs,
        "ledger",
        serde_json::to_value(NativeLedgerV2::from_parts(
            fixture.ledger.clone(),
            reference_accounting,
        ))
        .unwrap(),
    );
    fixture.record.ledger = ledger_ref;
    fixture.blobs = blobs;
    u8_bind(&mut fixture, tools);
    fixture
}

fn u8_lowered(fixture: &K2MessagesFixture, core: &k2_native::NativeHistoryCore) -> serde_json::Value {
    serde_json::to_value(build_messages_request(&fixture.projected_request(core))).unwrap()
}

fn u8_tool_names(body: &serde_json::Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn messages_departed_reference_invalidates_native_group() {
    use k2_projection::NativeHistoryAction;
    let fixture = u8_backed_fixture(&["lookup", "read"]);
    let backed = fixture.core(true).unwrap();
    assert_eq!(backed.decision.groups[0].action, NativeHistoryAction::Keep);
    assert!(backed
        .decision
        .members
        .iter()
        .all(|member| member.action == NativeHistoryAction::Keep));
    let kept = u8_lowered(&fixture, &backed);
    assert!(
        kept.to_string().contains("server_tool_use"),
        "a fully backed group keeps the native blocks"
    );
    assert!(
        u8_tool_names(&kept).iter().any(|name| name == "alpha__lookup")
            && u8_tool_names(&kept).iter().any(|name| name == "alpha__read"),
        "backed names stay the real declarations"
    );

    let mut drop_one = u8_backed_fixture(&["lookup", "read"]);
    let lookup = drop_one.request.tools[0].clone();
    u8_bind(&mut drop_one, vec![lookup]);
    let demoted = drop_one.core(true).unwrap();
    assert_eq!(demoted.decision.groups[0].action, NativeHistoryAction::F);
    assert!(
        demoted
            .decision
            .members
            .iter()
            .all(|member| member.action == NativeHistoryAction::F),
        "one departed reference demotes the whole group"
    );
    let body = u8_lowered(&drop_one, &demoted);
    let rendered = body.to_string();
    assert!(!rendered.contains("server_tool_use"));
    assert!(rendered.contains("Historical search"));
    assert!(
        !u8_tool_names(&body).iter().any(|name| name == "alpha__read"),
        "the departed tool is not resurrected"
    );

    let mut drop_all = u8_backed_fixture(&["lookup", "read"]);
    u8_bind(&mut drop_all, Vec::new());
    let demoted = drop_all.core(true).unwrap();
    assert!(demoted
        .decision
        .members
        .iter()
        .all(|member| member.action == NativeHistoryAction::F));
    let body = u8_lowered(&drop_all, &demoted);
    let names = u8_tool_names(&body);
    assert!(names.iter().all(|name| name != "alpha__lookup" && name != "alpha__read"));
    assert!(!body.to_string().contains("server_tool_use"));

    let mut mismatched = u8_backed_fixture(&["lookup", "read"]);
    let mut tools = mismatched.request.tools.clone();
    tools[1].parameters = serde_json::json!({
        "type": "object",
        "properties": {"other": {"type": "string"}},
        "additionalProperties": false
    });
    u8_bind(&mut mismatched, tools);
    let demoted = mismatched.core(true).unwrap();
    assert_eq!(demoted.decision.groups[0].action, NativeHistoryAction::F);
    assert!(demoted
        .decision
        .members
        .iter()
        .all(|member| member.action == NativeHistoryAction::F));
    let body = u8_lowered(&mismatched, &demoted);
    assert!(!body.to_string().contains("server_tool_use"));

    let empty = u8_backed_fixture(&[]);
    let kept = empty.core(true).unwrap();
    assert_eq!(kept.decision.groups[0].action, NativeHistoryAction::Keep);
    let body = u8_lowered(&empty, &kept);
    let blocks = k2_native_blocks(&body);
    assert_eq!(blocks.len(), 2);
    assert!(
        blocks[1]["content"]["tool_references"]
            .as_array()
            .unwrap()
            .is_empty(),
        "an empty result does not gain a synthetic reference"
    );
}

#[test]
fn messages_native_replay_preserves_client_and_cache_checks() {
    let fixture = u8_backed_fixture(&["lookup", "read"]);
    let mut paired = ConversationItem::assistant("checking the records");
    if let ConversationItem::Assistant(assistant) = &mut paired {
        assistant.tool_calls.push(ToolCall {
            namespace: None,
            id: "client_ok".into(),
            name: "alpha__lookup".into(),
            arguments: "{\"query\":\"records\"}".into(),
        });
    }
    let mut orphan = ConversationItem::assistant("");
    if let ConversationItem::Assistant(assistant) = &mut orphan {
        assistant.tool_calls.push(ToolCall {
            namespace: None,
            id: "client_orphan".into(),
            name: "alpha__read".into(),
            arguments: "{\"query\":\"missing\"}".into(),
        });
    }
    let mut request = fixture.request.clone();
    request.items = vec![
        ConversationItem::user("Find records"),
        paired,
        ConversationItem::tool_result("client_ok", "records found"),
        orphan,
        fixture.request.items[1].clone(),
        fixture.request.items[3].clone(),
        ConversationItem::user("Continue"),
    ];
    request.tool_cache_breakpoint = Some(ToolCacheBreakpoint::Last);
    request.native_history = Some(crate::request_validation::NativeHistoryRequest::new(
        fixture.context(),
        None,
    ));
    let body = serde_json::to_value(build_messages_request(&request)).unwrap();
    let rendered = body.to_string();
    assert!(rendered.contains("client_ok"));
    assert!(!rendered.contains("client_orphan"));
    assert!(rendered.contains("server_tool_use"));
    for message in body["messages"].as_array().unwrap() {
        for part in message["content"].as_array().unwrap() {
            if matches!(
                part["type"].as_str(),
                Some("server_tool_use" | "tool_search_tool_result")
            ) {
                assert!(
                    part.get("cache_control").is_none(),
                    "a native server block carries no cache marker"
                );
            }
        }
    }
    let tools = body["tools"].as_array().unwrap();
    let marked = tools
        .iter()
        .position(|tool| tool.get("cache_control").is_some())
        .expect("the last static client tool carries the cache marker");
    assert_eq!(tools[marked]["name"], "alpha__read");
    assert!(tools
        .iter()
        .skip(marked + 1)
        .all(|tool| tool.get("cache_control").is_none()));
    assert!(tools
        .iter()
        .skip(marked + 1)
        .any(|tool| tool["name"] == "DeferredToolPlaceholder"));
}

#[test]
fn kpu4_f3b_positional_cut_omits_owner_none_block() {
    let signed = |id: &str, text: &str, sig: &str| {
        ConversationItem::Reasoning(
            crate::rs::ReasoningItem {
                id: Some(id.to_owned()),
                summary: vec![crate::rs::SummaryPart::SummaryText(
                    crate::rs::SummaryTextContent {
                        text: text.to_owned(),
                    },
                )],
                content: None,
                encrypted_content: Some(sig.to_owned()),
                status: None,
            }
            .into(),
        )
    };
    let disc = ConversationItem::Discovery {
        item: super::tool_search::ToolSearchItem::from_wire(serde_json::json!({
            "type": "server_tool_use",
            "id": "srvtoolu_kpu4_unit",
            "name": "tool_search_tool_bm25",
            "input": {"query": "lookup"}
        }))
        .expect("server discovery"),
    };

    // Case 1: owner_models[item_idx] == None (no Assistant with Some(model_id))
    // and req.model = None (r8_active == false) so R8 does not suppress it.
    // The positional cut MUST still omit the post-cut block (kills m04 and m08).
    let items_owner_none = vec![
        ConversationItem::user("u1"),
        signed("r0", "before cut", "sig_BEFORE_CUT"),
        disc.clone(),
        signed("r1", "owner none after cut", "sig_OWNER_NONE_CUT"),
        ConversationItem::assistant("neutral reply without model_id"),
        ConversationItem::user("u2"),
    ];
    let mut req = ConversationRequest::from_items(items_owner_none);
    req.model = None;
    req.thinking_cut_after_item = Some(2);
    let body = serde_json::to_string(&build_messages_request(&req)).unwrap();
    assert!(
        body.contains("sig_BEFORE_CUT"),
        "pre-cut thinking must be kept: {body}"
    );
    assert!(
        !body.contains("sig_OWNER_NONE_CUT"),
        "KPU4_M04_UNIT: positional cut must omit owner-None thinking after cut: {body}"
    );

    // Case 2: Claude-owned thinking with open-turn bound (`thinking_cut_before_item`).
    let items_claude = vec![
        ConversationItem::user("u1"),
        signed("r0", "t0", "sig_CLAUDE_T0"),
        disc,
        signed("r1", "t1", "sig_CLAUDE_T1"),
        ConversationItem::assistant_with_model("a1", "claude-sonnet-4-6"),
        ConversationItem::user("u2"),
        signed("r2", "t2 open turn", "sig_CLAUDE_T2_OPEN"),
        ConversationItem::assistant_with_model("a2", "claude-sonnet-4-6"),
    ];
    let mut req2 = ConversationRequest::from_items(items_claude).with_model("claude-sonnet-4-6");
    req2.thinking_cut_after_item = Some(2);
    req2.thinking_cut_before_item = Some(6);
    let body2 = serde_json::to_string(&build_messages_request(&req2)).unwrap();
    assert!(body2.contains("sig_CLAUDE_T0"), "T0 before cut kept: {body2}");
    assert!(
        !body2.contains("sig_CLAUDE_T1"),
        "KPU4_M08_UNIT: T1 after cut omitted: {body2}"
    );
    assert!(
        body2.contains("sig_CLAUDE_T2_OPEN"),
        "open-turn T2 at/after thinking_cut_before_item preserved: {body2}"
    );
}

#[test]
fn tool_search_variants_default_declares_only_bm25() {
    let request = nfdb_admitted(nfdb_req(nfdb_tools()));
    let searches: Vec<_> = nfdb_tools_json(&request)
        .into_iter()
        .filter(|tool| tool["type"].as_str().is_some_and(|kind| kind.starts_with("tool_search_tool_")))
        .collect();
    assert_eq!(searches, vec![serde_json::json!({
        "type": "tool_search_tool_bm25_20251119", "name": "tool_search_tool_bm25"
    })]);
}

#[test]
fn tool_search_variants_are_ignored_outside_admitted_messages() {
    let request = nfdb_admitted(nfdb_req(nfdb_tools()));
    let responses = serde_json::to_value(crate::rs::CreateResponse::from(&request)).unwrap();
    let gemini = serde_json::to_value(build_generate_content_request(&request)).unwrap();
    let unadmitted = nfdb_row_flag_off(request.clone());
    let messages = serde_json::to_value(build_messages_request(&unadmitted)).unwrap();
    for names in [vec!["bm25"], vec!["regex"], vec!["bm25", "regex"], vec!["regex", "bm25"]] {
        let mut configured = request.clone();
        configured.tool_search_variants = Some(serde_json::from_value(serde_json::json!(names)).unwrap());
        assert_eq!(serde_json::to_value(crate::rs::CreateResponse::from(&configured)).unwrap(), responses);
        assert_eq!(serde_json::to_value(build_generate_content_request(&configured)).unwrap(), gemini);
        configured.search_admission = unadmitted.search_admission;
        assert_eq!(serde_json::to_value(build_messages_request(&configured)).unwrap(), messages);
    }
}

#[test]
fn tool_search_variants_configured_messages_preserves_declaration_order() {
    for names in [vec!["bm25"], vec!["regex"], vec!["bm25", "regex"], vec!["regex", "bm25"]] {
        let mut request = nfdb_admitted(nfdb_req(nfdb_tools()));
        request.tool_search_variants = Some(serde_json::from_value(serde_json::json!(names)).unwrap());
        let searches: Vec<_> = nfdb_tools_json(&request).into_iter()
            .filter(|tool| tool["type"].as_str().is_some_and(|kind| kind.starts_with("tool_search_tool_")))
            .collect();
        let expected: Vec<_> = names.into_iter().map(|name| serde_json::json!({
            "type": format!("tool_search_tool_{name}_20251119"), "name": format!("tool_search_tool_{name}")
        })).collect();
        assert_eq!(searches, expected);
    }
}

#[test]
fn tool_search_variants_either_history_replays_under_each_selection() {
    for historical in ["bm25", "regex"] {
        for names in [vec!["bm25"], vec!["regex"], vec!["bm25", "regex"], vec!["regex", "bm25"]] {
            let input = if historical == "regex" { serde_json::json!({"pattern":"^history__lookup$"}) }
                else { serde_json::json!({"query":"history__lookup"}) };
            let name = format!("tool_search_tool_{historical}");
            let call = serde_json::json!({"type":"server_tool_use","id":"srv_history","name":name,"input":input});
            let result = serde_json::json!({"type":"tool_search_tool_result","tool_use_id":"srv_history",
                "content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"history__lookup"}]}});
            let mut tool = d2_tool("history__lookup");
            tool.exposure = ToolExposure::Deferred;
            let mut request = nfdb_admitted(nfdb_req(vec![tool]));
            request.items.extend([call, result].into_iter().map(|raw| ConversationItem::Discovery {
                item: ToolSearchItem::from_wire(raw).unwrap(),
            }));
            request.items.push(ConversationItem::user("Use the discovered tool again"));
            request.tool_search_variants = Some(serde_json::from_value(serde_json::json!(names)).unwrap());
            let body = build_messages_request(&request);
            let encoded = crate::request_validation::validate_and_encode_messages_request(&body).unwrap();
            let wire: serde_json::Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
            assert_eq!(wire["messages"][1]["content"], serde_json::json!([
                {"type":"tool_use","id":"srv_history","name":name,"input":input}
            ]));
            assert_eq!(wire["messages"][2]["content"][0], serde_json::json!({
                "type":"tool_result","tool_use_id":"srv_history","content":[{"type":"tool_reference","tool_name":"history__lookup"}]
            }));
            let searches: Vec<_> = wire["tools"].as_array().unwrap().iter()
                .filter_map(|tool| tool["type"].as_str()).filter(|kind| kind.starts_with("tool_search_tool_")).collect();
            let expected: Vec<_> = names.into_iter().map(|name| format!("tool_search_tool_{name}_20251119")).collect();
            assert_eq!(searches, expected);
        }
    }
}

#[test]
fn tool_search_variants_absent_preserves_legacy_server_tool_order() {
    let entries = [
        serde_json::json!({"type":"tool_search_tool_bm25_20251119","name":"tool_search_tool_bm25"}),
        serde_json::json!({"type":"tool_search_tool_regex_20251119","name":"tool_search_tool_regex"}),
    ];
    for mut selected in [vec![0], vec![1], vec![0, 1], vec![1, 0]] {
        let mut request = nfdb_admitted(nfdb_req(nfdb_tools()));
        request.server_tools = Some(selected.iter().map(|index| {
            entries[*index]["type"].as_str().unwrap().to_owned()
        }).collect());
        if !selected.contains(&0) {
            selected.push(0);
        }
        let expected: Vec<_> = selected.into_iter().map(|index| entries[index].clone()).collect();
        let actual: Vec<_> = nfdb_tools_json(&request).into_iter()
            .filter(|tool| tool["type"].as_str().is_some_and(|kind| kind.starts_with("tool_search_tool_")))
            .collect();
        assert_eq!(actual, expected);
    }
}

#[test]
fn regex_discovery_summary_preserves_the_pattern() {
    let pattern = r"^fleet__storage_(volume_size|snapshot_create)$";
    let raw = serde_json::json!({
        "type":"server_tool_use", "id":"srvtoolu_regex_summary",
        "name":"tool_search_tool_regex", "input":{"pattern":pattern,"limit":2}
    });
    let item = super::tool_search::ToolSearchItem::from_wire(raw.clone()).unwrap();
    assert_eq!(item.text_summary(), format!("[tool_search regex] {pattern:?}"));
    assert_eq!(item.query(), None);
    assert_eq!(item.raw(), &raw);
}

#[test]
fn regex_legacy_query_only_summary_is_preserved() {
    let raw = serde_json::json!({
        "type":"server_tool_use", "id":"srvtoolu_regex_legacy",
        "name":"tool_search_tool_regex", "input":{"query":"kinds"}
    });
    let item = super::tool_search::ToolSearchItem::from_wire(raw.clone()).unwrap();
    assert_eq!(item.text_summary(), "[tool_search] \"kinds\"");
    assert_eq!(item.raw(), &raw);
}

#[test]
fn model_bound_strip_drops_redacted_with_reasoning() {
    let redacted_carrier: ConversationItem = serde_json::from_value(serde_json::json!({
        "type": "reasoning",
        "id": "",
        "summary": [],
        "redacted_thinking": "opaque-model-bound"
    }))
    .expect("deserialize redacted carrier");
    let signed_reasoning: ConversationItem = serde_json::from_value(serde_json::json!({
        "type": "reasoning",
        "id": "",
        "summary": [{"type": "summary_text", "text": "signed thought"}],
        "encrypted_content": "sig-model-bound"
    }))
    .expect("deserialize signed reasoning");

    let mut items = vec![
        ConversationItem::user("q1"),
        signed_reasoning,
        redacted_carrier,
        ConversationItem::assistant_with_model("a1", "claude-sonnet-4-6"),
        ConversationItem::user("q2"),
    ];
    let dropped = super::drop_model_bound_items(&mut items);
    assert_eq!(dropped, 2, "both signed reasoning and redacted carrier must drop");
    assert!(
        !items.iter().any(|item| matches!(item, ConversationItem::Reasoning(_))),
        "no Reasoning items remain after drop_model_bound_items"
    );
    assert_eq!(items.len(), 3);
}

#[test]
fn redacted_thinking_respects_r8_thinking_cut_and_empty_guard() {
    let make_redacted = |data: &str| -> ConversationItem {
        serde_json::from_value(serde_json::json!({
            "type": "reasoning",
            "id": "",
            "summary": [],
            "redacted_thinking": data
        }))
        .expect("deserialize redacted carrier")
    };
    let assistant_blocks = |req: &ConversationRequest| -> Vec<serde_json::Value> {
        let built = build_messages_request(req);
        let body = serde_json::to_value(&built).expect("serialize MessagesRequest");
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .flat_map(|m| m["content"].as_array().unwrap().clone())
            .collect()
    };

    // R8: foreign non-Claude owner is suppressed on a Claude request.
    let foreign_req = ConversationRequest {
        model: Some("claude-sonnet-4-6".into()),
        items: vec![
            ConversationItem::user("q1"),
            make_redacted("opaque-foreign"),
            ConversationItem::assistant_with_model("a1", "gpt-5.4"),
            ConversationItem::user("q2"),
        ],
        ..Default::default()
    };
    assert!(
        !assistant_blocks(&foreign_req)
            .iter()
            .any(|b| b["type"] == "redacted_thinking"),
        "R8 must suppress redacted_thinking owned by a foreign non-Claude model"
    );

    // R8: ownerless (model_id: None) redacted carrier fails closed on a named model request.
    let ownerless_req = ConversationRequest {
        model: Some("claude-sonnet-4-6".into()),
        items: vec![
            ConversationItem::user("q1"),
            make_redacted("opaque-ownerless"),
            ConversationItem::assistant("a1"),
            ConversationItem::user("q2"),
        ],
        ..Default::default()
    };
    assert!(
        !assistant_blocks(&ownerless_req)
            .iter()
            .any(|b| b["type"] == "redacted_thinking"),
        "R8 must fail closed on ownerless redacted_thinking when request model is set"
    );

    // R8: sibling Claude model (Vertex boundary) is permitted on a Claude request.
    let cross_claude_req = ConversationRequest {
        model: Some("claude-sonnet-4-6".into()),
        items: vec![
            ConversationItem::user("q1"),
            make_redacted("opaque-cross-claude"),
            ConversationItem::assistant_with_model("a1", "claude-opus-4-6"),
            ConversationItem::user("q2"),
        ],
        ..Default::default()
    };
    assert!(
        assistant_blocks(&cross_claude_req)
            .iter()
            .any(|b| b["type"] == "redacted_thinking" && b["data"] == "opaque-cross-claude"),
        "R8 must permit cross-Claude redacted_thinking on a Claude request"
    );

    // Positional thinking cut suppresses redacted_thinking inside the cut window.
    let cut_req = ConversationRequest {
        model: Some("claude-sonnet-4-6".into()),
        thinking_cut_after_item: Some(0),
        items: vec![
            ConversationItem::user("q1"),
            make_redacted("opaque-cut"),
            ConversationItem::assistant_with_model("a1", "claude-sonnet-4-6"),
            ConversationItem::user("q2"),
        ],
        ..Default::default()
    };
    assert!(
        !assistant_blocks(&cut_req)
            .iter()
            .any(|b| b["type"] == "redacted_thinking"),
        "thinking_cut_after_item must suppress redacted_thinking inside the cut window"
    );

    // Empty redacted_thinking loaded from storage emits no block.
    let empty_req = ConversationRequest {
        model: Some("claude-sonnet-4-6".into()),
        items: vec![
            ConversationItem::user("q1"),
            make_redacted(""),
            ConversationItem::assistant_with_model("a1", "claude-sonnet-4-6"),
            ConversationItem::user("q2"),
        ],
        ..Default::default()
    };
    assert!(
        !assistant_blocks(&empty_req)
            .iter()
            .any(|b| b["type"] == "redacted_thinking"),
        "empty redacted_thinking must not emit a content block"
    );
}
