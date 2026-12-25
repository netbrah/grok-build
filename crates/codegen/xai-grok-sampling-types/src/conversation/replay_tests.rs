use super::*;
use crate::{InputModality, WireCapabilities};
use ConversationItem as Item;

fn affinity(wire: ReplayWire) -> ReplayAffinity {
    ReplayAffinity {
        provider_id: "fixture".into(),
        endpoint_origin: "https://example.invalid".into(),
        account_scope: "user-1".into(),
        wire_model_id: "model".into(),
        enc_affinity_pin: "pin-1".into(),
        responses_framing: "native".into(),
        thinking_enabled: true,
        replay_affecting_betas: Default::default(),
        wire,
    }
}

fn call(id: &str) -> Item {
    Item::assistant_tool_calls(vec![ToolCall {
        namespace: None,
        id: id.into(),
        name: "read".into(),
        arguments: "{}".into(),
    }])
}

fn call_id(item: &Item) -> &str {
    let Item::Assistant(assistant) = item else {
        panic!("expected call")
    };
    &assistant.tool_calls.first().unwrap().id
}

#[test]
fn replay_aliases_are_reversible_and_stable_across_appends_and_reload() {
    for (wire, cap) in [
        (ReplayWire::Chat, 40),
        (ReplayWire::Responses, usize::MAX),
        (ReplayWire::GenerateContent, 64),
        (ReplayWire::Interactions, 64),
        (ReplayWire::Messages, 64),
    ] {
        let mut history = vec![call("a.b"), Item::tool_result("a.b", "one")];
        let prefix = HistoryProjector::wire_history(&history, wire, true);
        let first = prefix.ids.wire_id(0).unwrap();
        for raw in ["a_b", &"x".repeat(65), first, "a.b"] {
            let mut response = vec![call(raw)];
            HistoryProjector::bind_calls(&history, &mut response);
            let result = Item::tool_result(call_id(response.first().unwrap()), "ok");
            history.extend(response);
            history.push(result);
        }
        let view = HistoryProjector::wire_history(&history, wire, true);
        assert_eq!(view.items.len(), history.len());
        assert_eq!(view.ids.wire_id(0), Some(first));
        let mut aliases = std::collections::BTreeSet::new();
        for (index, pair) in view.items.chunks_exact(2).enumerate() {
            let id = call_id(pair.first().unwrap());
            assert!(id.len() <= cap && aliases.insert(id));
            assert_eq!(view.original(id), Some((index * 2, 0)));
            assert!(matches!(pair.last(), Some(Item::ToolResult(t)) if t.tool_call_id == id));
        }
        let bytes = serde_json::to_vec(history.get(4..).unwrap()).unwrap();
        let tail: Vec<Item> = serde_json::from_slice(&bytes).unwrap();
        let sliced = HistoryProjector::wire_history(&tail, wire, true);
        assert_eq!(sliced.ids.wire_id(3), view.ids.wire_id(3));
        assert_eq!(sliced.ids.wire_id(4), view.ids.wire_id(4));
    }
}

#[test]
fn literal_pipe_is_opaque_unless_encoded_by_responses() {
    for (wire, explicit, expected) in [
        (ReplayWire::Responses, true, "call"),
        (ReplayWire::Responses, false, "call|item"),
        (ReplayWire::Chat, true, "call|item"),
    ] {
        let mut history = vec![call("call|item"), Item::tool_result("call|item", "ok")];
        HistoryProjector::stamp(&mut history, &affinity(wire), 0, &Default::default());
        if explicit && let Some(Item::Assistant(a)) = history.first_mut() {
            a.replay.as_mut().unwrap().composite_calls.insert(0);
        }
        let view = HistoryProjector::wire_history(&history, ReplayWire::Responses, true);
        assert_eq!(view.ids.wire_id(0), Some(expected));
        assert!(
            matches!(view.items.last(), Some(Item::ToolResult(t)) if t.tool_call_id == expected)
        );
    }
}

fn signed(wire: ReplayWire, signature: &str) -> ConversationRequest {
    let mut reasoning = synthesized_reasoning_item("neutral text");
    reasoning.encrypted_content = Some(signature.into());
    let mut request = ConversationRequest::from_items(vec![
        Item::user("question"),
        Item::Reasoning(reasoning.into()),
        Item::assistant("reply"),
    ]);
    HistoryProjector::stamp(&mut request.items, &affinity(wire), 0, &Default::default());
    request
}

fn signature(request: &ConversationRequest) -> Option<&str> {
    request.items.iter().find_map(|item| match item {
        Item::Reasoning(r) => r.encrypted_content.as_deref(),
        _ => None,
    })
}

#[test]
fn signed_reasoning_uses_full_route_and_never_changes_canonical_history() {
    for wire in [
        ReplayWire::GenerateContent,
        ReplayWire::Interactions,
        ReplayWire::Messages,
        ReplayWire::Responses,
    ] {
        let stored = signed(wire, "native");
        let exact = affinity(wire);
        let mut send = stored.clone();
        HistoryProjector::project(&mut send, &exact, &Default::default());
        assert_eq!(signature(&send), Some("native"));
        let mut crossed = vec![exact.clone(); 4];
        for (n, other) in crossed.iter_mut().enumerate() {
            match n {
                0 => other.enc_affinity_pin.push('2'),
                1 => other.account_scope.push('2'),
                2 => other.endpoint_origin.push('2'),
                _ => other.account_scope.clear(),
            }
            let mut send = stored.clone();
            HistoryProjector::project(&mut send, other, &Default::default());
            assert!(signature(&send).is_none());
            assert_eq!(signature(&stored), Some("native"));
        }
    }
    let mut sentinel = signed(
        ReplayWire::GenerateContent,
        SKIP_THOUGHT_SIGNATURE_VALIDATOR,
    );
    HistoryProjector::project(
        &mut sentinel,
        &affinity(ReplayWire::Interactions),
        &Default::default(),
    );
    assert_eq!(signature(&sentinel), Some(SKIP_THOUGHT_SIGNATURE_VALIDATOR));
    let mut rewritten = signed(ReplayWire::Messages, "signed");
    HistoryProjector::prefix_rewritten(&mut rewritten.items, 1);
    HistoryProjector::project(
        &mut rewritten,
        &affinity(ReplayWire::Messages),
        &Default::default(),
    );
    assert!(signature(&rewritten).is_none());
}

#[test]
fn no_image_in_anthropic_error_result_and_cross_turn_adjacency() {
    let url = "data:image/png;base64,AAAA";
    let mut user = Item::user("next");
    user.add_image(url);
    let stored = ConversationRequest::from_items(vec![
        Item::user("q"),
        call("tool"),
        user,
        Item::tool_result_error_with_images(
            "tool",
            "failed",
            vec![ContentPart::Image { url: url.into() }],
        ),
    ]);
    let route = affinity(ReplayWire::Messages);
    let mut caps = WireCapabilities::default();
    let mut send = stored.clone();
    HistoryProjector::project(&mut send, &route, &caps);
    assert!(!serde_json::to_string(&send.items).unwrap().contains("AAAA"));
    caps.input_modalities.insert(InputModality::Image);
    let mut send = stored.clone();
    HistoryProjector::project(&mut send, &route, &caps);
    let wire = serde_json::to_value(build_messages_request(&send)).unwrap();
    let content = wire
        .pointer("/messages/2/content")
        .unwrap()
        .as_array()
        .unwrap();
    let result = content.first().unwrap();
    assert_eq!(result.get("type").unwrap(), "tool_result");
    assert_eq!(result.get("is_error").unwrap(), true);
    assert!(!result.to_string().contains("AAAA"));
    assert_eq!(
        content
            .iter()
            .filter(|part| part.get("type").is_some_and(|t| t == "image"))
            .count(),
        2
    );
    assert_eq!(
        serde_json::to_string(&stored.items)
            .unwrap()
            .matches("AAAA")
            .count(),
        2
    );
}

#[test]
fn refusal_projection_uses_provenance_and_interactions_merges_adjacent_users() {
    let mut items = vec![
        Item::user("same words"),
        Item::assistant("same words"),
        Item::user("follow up"),
        Item::assistant("private diagnostic"),
    ];
    for (item, kind) in items
        .iter_mut()
        .skip(1)
        .step_by(2)
        .zip([RefusalProvenance::Api, RefusalProvenance::SyntheticError])
    {
        if let Item::Assistant(a) = item {
            a.replay.get_or_insert_with(Default::default).refusal = Some(kind);
        }
    }
    let request = ConversationRequest::from_items(items).with_model("gemini-helium");
    let wire = build_interactions_request(&request);
    assert_eq!(wire.input.len(), 2);
    let text = serde_json::to_string(&wire).unwrap();
    assert_eq!(text.matches("same words").count(), 1);
    assert!(text.contains("follow up") && text.contains("error"));
    assert!(!text.contains("private diagnostic"));
    assert_eq!(request.items.len(), 4);
}
