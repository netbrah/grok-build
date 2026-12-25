//! Encoder pins for hosted tool search unit 4.
//!
//! Local compaction is pinned only through `local_tail`, a hand-rolled window
//! that keeps a complete pair; production `for_compaction` keeps no
//! `Discovery` at all (ruling 10). A hosted pair is absent after a Codex
//! remote-compaction install. A switch between Responses and Messages drops
//! the other family's pair; Chat Completions and GenerateContent keep it and
//! render text. The Codex splice refuses Messages kinds even when that drop was
//! skipped. `FORMAL_TRACE_OUT`, when set, receives the encoded bodies.
//! `FORMAL_MUTANT_OUT` receives the pre-fix leak (`today_no_arm` /
//! `project_one_direction`): Messages kinds spliced onto a Responses body.

use super::projection::{Boundary, TargetRoute, project_switch_history};
use super::responses::{SearchAdmission, responses_route_body};
use super::*;
use crate::types::ApiBackend;
use serde_json::{Value, json};
use std::io::Write;

fn disc(raw: Value) -> ConversationItem {
    ConversationItem::Discovery {
        item: tool_search::ToolSearchItem::from_wire(raw).expect("discovery fixture"),
    }
}

fn shipping_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {"order_id": {"type": "string"}},
        "required": ["order_id"],
        "additionalProperties": false
    })
}

fn loaded_tool(name: &str) -> Value {
    json!({
        "type": "function",
        "name": name,
        "description": "Look up the shipping ETA for an order ID.",
        "parameters": shipping_parameters(),
        "output_schema": null
    })
}

fn server_call(id: &str) -> Value {
    json!({
        "id": id,
        "arguments": {"paths": ["lookup_shipping_eta"]},
        "call_id": null,
        "execution": "server",
        "status": "completed",
        "type": "tool_search_call",
        "created_by": "server"
    })
}

fn server_output(id: &str) -> Value {
    json!({
        "id": id,
        "call_id": null,
        "execution": "server",
        "status": "completed",
        "tools": [loaded_tool("lookup_shipping_eta")],
        "type": "tool_search_output",
        "created_by": "server",
        "tools_dropped": ["internal_only"]
    })
}

fn messages_call(id: &str) -> Value {
    json!({
        "type": "server_tool_use",
        "id": id,
        "name": "tool_search_tool_regex",
        "input": {"query": "lookup_shipping_eta"}
    })
}

fn messages_output(id: &str) -> Value {
    json!({
        "type": "tool_search_tool_result",
        "tool_use_id": id,
        "content": {
            "type": "tool_search_tool_search_result",
            "tool_references": [{"tool_name": "lookup_shipping_eta"}]
        }
    })
}

fn tool_call(id: &str, name: &str, namespace: Option<&str>) -> ToolCall {
    ToolCall {
        namespace: namespace.map(str::to_owned),
        id: std::sync::Arc::<str>::from(id),
        name: name.to_owned(),
        arguments: std::sync::Arc::<str>::from(r#"{"order_id":"7"}"#),
    }
}

fn server_request(items: Vec<ConversationItem>) -> ConversationRequest {
    let mut request = ConversationRequest::from_items(items).with_model("gpt-6.1-sol");
    request.tool_search = crate::ToolSearchMode::Server;
    request.tools = vec![
        ToolSpec {
            name: "lookup_shipping_eta".into(),
            description: Some("Look up the shipping ETA for an order ID.".into()),
            parameters: shipping_parameters(),
            exposure: ToolExposure::Deferred,

            namespace: None,
        },
        ToolSpec {
            name: "lookup_order_status".into(),
            description: Some("Look up whether an order has shipped.".into()),
            parameters: shipping_parameters(),
            exposure: ToolExposure::Deferred,

            namespace: None,
        },
    ];
    request
}

fn responses_round() -> ConversationRequest {
    server_request(vec![
        ConversationItem::user("older turn"),
        ConversationItem::assistant("noted"),
        ConversationItem::user("when does order 7 ship?"),
        disc(server_call("tsc_u4")),
        disc(server_output("tso_u4")),
        ConversationItem::assistant_tool_calls(vec![tool_call(
            "call_eta",
            "lookup_shipping_eta",
            Some("mcp__orders"),
        )]),
        ConversationItem::tool_result("call_eta", "ships Friday"),
    ])
}

fn messages_round() -> ConversationRequest {
    server_request(vec![
        ConversationItem::user("when does order 7 ship?"),
        disc(messages_call("srvtoolu_u4")),
        disc(messages_output("srvtoolu_u4")),
        ConversationItem::assistant_tool_calls(vec![tool_call(
            "call_eta_m",
            "lookup_shipping_eta",
            Some("mcp__orders"),
        )]),
        ConversationItem::tool_result("call_eta_m", "ships Friday"),
    ])
}

fn route(backend: ApiBackend) -> TargetRoute {
    let boundary = if backend == ApiBackend::Messages {
        Boundary::Vertex
    } else {
        Boundary::AzStrict
    };
    TargetRoute::new(
        backend,
        boundary,
        SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        },
    )
}

fn project(items: &[ConversationItem], backend: ApiBackend) -> projection::ProjectedHistory {
    let boundary = route(backend.clone()).boundary();
    project_switch_history(items, "gpt-6.1-sol", boundary, None, &route(backend))
}

fn apply_codex_splices(request: &ConversationRequest, body: &mut Value) {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };
    for replacement in request.raw_responses_input_replacements(ResponsesReplayDialect::Codex) {
        if let Some(slot) = input.get_mut(replacement.input_item_index) {
            *slot = replacement.value;
        }
    }
}

fn encoded(request: &ConversationRequest) -> Value {
    let mut body = responses_route_body(request);
    apply_codex_splices(request, &mut body);
    body
}

fn input_of(body: &Value) -> &[Value] {
    body.get("input")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn hosted_types(value: &Value) -> Vec<&'static str> {
    fn walk(value: &Value, out: &mut Vec<&'static str>) {
        match value {
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            Value::Object(map) => {
                if let Some(kind) = map.get("type").and_then(Value::as_str) {
                    if let Some(kind) = match kind {
                        "tool_search_call" => Some("tool_search_call"),
                        "tool_search_output" => Some("tool_search_output"),
                        "server_tool_use" => Some("server_tool_use"),
                        "tool_search_tool_result" => Some("tool_search_tool_result"),
                        _ => None,
                    } {
                        out.push(kind);
                    }
                }
                for child in map.values() {
                    walk(child, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, &mut out);
    out
}

fn assert_no_response_only(body: &Value, label: &str) {
    for (index, item) in input_of(body).iter().enumerate() {
        assert!(
            item.get("created_by").is_none() && item.get("tools_dropped").is_none(),
            "{label} input[{index}] carries a response-only key: {item}"
        );
    }
}

fn assert_server_tools(body: &Value, label: &str) {
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{label} tools"));
    assert_eq!(
        tools.first(),
        Some(&json!({"type": "tool_search"})),
        "{label} tools[0]"
    );
    for name in ["lookup_shipping_eta", "lookup_order_status"] {
        let tool = tools
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name));
        assert_eq!(
            tool.and_then(|tool| tool.get("defer_loading")),
            Some(&Value::Bool(true)),
            "{label} {name} defer_loading"
        );
    }
}

fn discovery_kinds(items: &[ConversationItem]) -> Vec<&'static str> {
    items
        .iter()
        .filter_map(ConversationItem::discovery)
        .map(|item| item.kind().item_type())
        .collect()
}

fn namespace_of(items: &[ConversationItem], call_id: &str) -> Option<String> {
    items.iter().find_map(|item| match item {
        ConversationItem::Assistant(assistant) => assistant
            .tool_calls
            .iter()
            .find(|call| call.id.as_ref() == call_id)
            .and_then(|call| call.namespace.clone()),
        _ => None,
    })
}

fn local_tail(items: &[ConversationItem]) -> Vec<ConversationItem> {
    let raw_start = items
        .iter()
        .rposition(|item| matches!(item, ConversationItem::User(_)))
        .map_or(0, |index| index + 1);
    let start = tool_search::snap_index_over_discovery_pairs(items, raw_start);
    items[start..].to_vec()
}

fn compaction_item() -> ConversationItem {
    ConversationItem::BackendToolCall(BackendToolCallItem {
        kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
            source_affinity: None,
            id: "cmp_u4".into(),
            raw: json!({
                "type": "compaction",
                "encrypted_content": "opaque-v2-summary",
                "created_by": "server"
            }),
            cross_provider_fallback: None,
            mint_tag: None,
        }),
    })
}

fn write_lines(var: &str, lines: &[String]) {
    let Ok(path) = std::env::var(var) else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let mut file = std::fs::File::create(&path).unwrap_or_else(|error| {
        panic!("{var} {path} could not be created: {error}");
    });
    for line in lines {
        writeln!(file, "{line}").expect("trace line writes");
    }
}

fn trace_line(wire: &str, mode: Option<&str>, body: &Value) -> String {
    let mut line = serde_json::Map::new();
    line.insert("wire".into(), json!(wire));
    if let Some(mode) = mode {
        line.insert("mode".into(), json!(mode));
        line.insert(
            "deferred".into(),
            json!(["lookup_shipping_eta", "lookup_order_status"]),
        );
        line.insert("allow_list".into(), json!(true));
    }
    line.insert("body".into(), body.clone());
    serde_json::to_string(&Value::Object(line)).expect("trace line")
}

fn messages_body(items: Vec<ConversationItem>) -> Value {
    serde_json::to_value(super::messages::build_messages_request(&server_request(
        items,
    )))
    .expect("messages request serializes")
}

/// First RED: a Messages search is stored as `Discovery` for both halves, and
/// the Codex splice copies every kind. The encoded send must not carry
/// `server_tool_use` or `tool_search_tool_result`.
#[test]
fn messages_search_switched_to_codex_does_not_send_messages_kinds() {
    let request = messages_round();
    let body = encoded(&request);
    let leaked = hosted_types(&body);
    assert!(
        !leaked.contains(&"server_tool_use") && !leaked.contains(&"tool_search_tool_result"),
        "Codex send leaked Messages discovery: {leaked:?} body={body}"
    );
    assert!(
        request
            .raw_responses_input_replacements(ResponsesReplayDialect::Codex)
            .is_empty(),
        "Messages kinds must keep the placeholder"
    );
}

#[test]
fn projection_drops_foreign_hosted_pairs_both_ways() {
    let responses = responses_round();
    let to_messages = project(&responses.items, ApiBackend::Messages);
    assert_eq!(
        discovery_kinds(&to_messages.items),
        Vec::<&str>::new(),
        "Responses kinds must leave a Messages target"
    );
    let response_drops: Vec<usize> = to_messages
        .drops
        .iter()
        .filter(|drop| drop.reason.as_str() == "foreign_hosted_tool_search")
        .map(|drop| drop.index)
        .collect();
    assert_eq!(
        response_drops,
        vec![3, 4],
        "pair-atomic Responses drop, source order"
    );
    assert_eq!(
        namespace_of(&to_messages.items, "call_eta").as_deref(),
        Some("mcp__orders"),
        "the function call namespace is stored verbatim"
    );

    let messages = messages_round();
    let to_responses = project(&messages.items, ApiBackend::Responses);
    assert_eq!(discovery_kinds(&to_responses.items), Vec::<&str>::new());
    let message_drops: Vec<usize> = to_responses
        .drops
        .iter()
        .map(|drop| {
            assert_eq!(drop.reason.as_str(), "foreign_hosted_tool_search");
            drop.index
        })
        .collect();
    assert_eq!(message_drops, vec![1, 2]);
    assert_eq!(
        namespace_of(&to_responses.items, "call_eta_m").as_deref(),
        Some("mcp__orders")
    );

    let again = project(&to_responses.items, ApiBackend::Responses);
    assert!(
        again.drops.is_empty(),
        "a second switch does not drop again"
    );

    let kept = project(&responses.items, ApiBackend::Responses);
    assert!(kept.drops.is_empty());
    assert_eq!(
        discovery_kinds(&kept.items),
        ["tool_search_call", "tool_search_output"]
    );
    let kept_messages = project(&messages.items, ApiBackend::Messages);
    assert!(kept_messages.drops.is_empty());
    assert_eq!(
        discovery_kinds(&kept_messages.items),
        ["server_tool_use", "tool_search_tool_result"]
    );

    // Chat Completions and GenerateContent own neither family. Both pairs stay
    // and each encoder demotes them to text (the D3 stub, `projection.rs` D3
    // tier; `gemini.rs` `text_summary()`), so R→CC→R keeps the pair.
    for backend in [ApiBackend::ChatCompletions, ApiBackend::GenerateContent] {
        for (label, round, kinds) in [
            (
                "responses",
                &responses,
                ["tool_search_call", "tool_search_output"],
            ),
            (
                "messages",
                &messages,
                ["server_tool_use", "tool_search_tool_result"],
            ),
        ] {
            let kept = project(&round.items, backend.clone());
            assert!(
                kept.drops.is_empty(),
                "{backend:?} {label}: {:?}",
                kept.drops
            );
            assert_eq!(discovery_kinds(&kept.items), kinds, "{backend:?} {label}");
            assert_eq!(kept.items.len(), round.items.len(), "{backend:?} {label}");
        }
    }
}

/// D3 pin: a switch to a Chat Completions row keeps the hosted pair, and the
/// Chat Completions encoder renders each half as one bare assistant text stub.
/// Nothing hosted reaches the wire and no tool id is invented.
#[test]
fn chat_completions_switch_keeps_the_pair_as_the_d3_stub() {
    for (label, round) in [
        ("responses", responses_round()),
        ("messages", messages_round()),
    ] {
        let projected = project(&round.items, ApiBackend::ChatCompletions);
        assert!(projected.drops.is_empty(), "{label}: {:?}", projected.drops);
        let summaries: Vec<String> = projected
            .items
            .iter()
            .filter_map(ConversationItem::discovery)
            .map(|item| item.text_summary().to_string())
            .collect();
        assert_eq!(summaries.len(), 2, "{label}: both halves stay");
        let messages = conversation_to_chat_messages(projected.items.clone());
        let wire = serde_json::to_value(&messages).expect("chat messages serialize");
        assert!(hosted_types(&wire).is_empty(), "{label}: {wire}");
        let stubs: Vec<_> = messages
            .iter()
            .filter(|message| match &message.content {
                crate::types::MessageContent::Text(text) => summaries.contains(text),
                crate::types::MessageContent::Blocks(_) => false,
            })
            .collect();
        assert_eq!(stubs.len(), 2, "{label}: one stub per half in {wire}");
        for stub in stubs {
            assert!(stub.tool_calls.is_empty(), "{label}");
            assert_eq!(stub.tool_call_id, None, "{label}: no tool id is invented");
        }
    }
}

#[test]
fn projection_drop_is_pair_atomic_around_an_injected_row() {
    let items = vec![
        ConversationItem::user("when does order 7 ship?"),
        disc(server_call("tsc_split")),
        ConversationItem::system("injected between the halves"),
        disc(server_output("tso_split")),
        ConversationItem::assistant_tool_calls(vec![tool_call(
            "call_split",
            "lookup_shipping_eta",
            Some("mcp__orders"),
        )]),
        ConversationItem::tool_result("call_split", "ships Friday"),
    ];
    let projected = project(&items, ApiBackend::Messages);
    assert_eq!(
        projected
            .drops
            .iter()
            .map(|drop| (drop.index, drop.reason.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (1, "foreign_hosted_tool_search"),
            (3, "foreign_hosted_tool_search"),
        ]
    );
    assert!(
        projected
            .items
            .iter()
            .any(|item| matches!(item, ConversationItem::System(_)))
    );
    assert_eq!(
        namespace_of(&projected.items, "call_split").as_deref(),
        Some("mcp__orders")
    );
    assert!(discovery_kinds(&projected.items).is_empty());
}

#[test]
fn encoded_compact_request_strips_created_by_and_keeps_the_pair() {
    let request = responses_round();
    let body = encoded(&request);
    assert_no_response_only(&body, "compact request");
    assert_server_tools(&body, "compact request");
    assert_eq!(
        hosted_types(&body),
        ["tool_search_call", "tool_search_output"]
    );
    let stored = request
        .items
        .iter()
        .filter_map(ConversationItem::discovery)
        .any(|item| {
            item.raw().get("created_by").is_some() || item.raw().get("tools_dropped").is_some()
        });
    assert!(stored, "storage still holds the response-only keys");
}

#[test]
fn u4_switch_and_compaction_bodies_match_the_formal_trace() {
    let responses = responses_round();
    let messages = messages_round();
    let to_messages = project(&responses.items, ApiBackend::Messages);
    let to_responses = project(&messages.items, ApiBackend::Responses);
    let back = project(&to_messages.items, ApiBackend::Responses);

    let m_to_r = encoded(&server_request(to_responses.items.clone()));
    let r_to_m = messages_body(to_messages.items.clone());
    let third = encoded(&server_request(back.items.clone()));
    let local = encoded(&server_request(local_tail(&responses.items)));
    let compact_request = encoded(&responses);
    let mut after_remote = responses.items.clone();
    after_remote.retain(|item| matches!(item, ConversationItem::User(_)));
    after_remote.push(compaction_item());
    let post_remote = encoded(&server_request(after_remote));
    let unprojected_send = encoded(&messages);

    let lines = vec![
        trace_line("responses", Some("server"), &m_to_r),
        trace_line("messages", None, &r_to_m),
        trace_line("responses", Some("server"), &third),
        trace_line("responses", Some("server"), &local),
        trace_line("responses", Some("server"), &compact_request),
        trace_line("responses", Some("server"), &post_remote),
        trace_line("responses", Some("server"), &unprojected_send),
    ];
    let mut mutant_body = compact_request.clone();
    mutant_body["input"]
        .as_array_mut()
        .expect("input")
        .push(messages_call("srvtoolu_mutant"));
    mutant_body["input"]
        .as_array_mut()
        .expect("input")
        .push(messages_output("srvtoolu_mutant"));
    write_lines("FORMAL_TRACE_OUT", &lines);
    write_lines(
        "FORMAL_MUTANT_OUT",
        &[trace_line("responses", Some("server"), &mutant_body)],
    );

    assert!(hosted_types(&m_to_r).is_empty(), "M→R {m_to_r}");
    assert!(
        !hosted_types(&r_to_m)
            .iter()
            .any(|kind| { *kind == "tool_search_call" || *kind == "tool_search_output" }),
        "R→M {r_to_m}"
    );
    assert!(hosted_types(&third).is_empty(), "R→M→R {third}");
    let third_call = input_of(&third)
        .iter()
        .find(|item| item.get("name").and_then(Value::as_str) == Some("lookup_shipping_eta"))
        .expect("third request function_call");
    assert_eq!(
        third_call.get("namespace").and_then(Value::as_str),
        Some("mcp__orders")
    );
    assert_server_tools(&third, "third request");

    assert_eq!(
        hosted_types(&local),
        ["tool_search_call", "tool_search_output"],
        "local tail keeps the pair"
    );
    assert_no_response_only(&local, "local tail");
    assert_server_tools(&local, "local tail");

    assert_eq!(
        hosted_types(&compact_request),
        ["tool_search_call", "tool_search_output"]
    );
    assert_no_response_only(&compact_request, "compact request");
    assert_server_tools(&compact_request, "compact request");

    assert!(
        hosted_types(&post_remote).is_empty(),
        "post-remote {post_remote}"
    );
    assert_no_response_only(&post_remote, "post-remote");
    assert_server_tools(&post_remote, "post-remote");
    assert!(
        input_of(&post_remote)
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("compaction"))
    );

    assert!(
        hosted_types(&unprojected_send).is_empty(),
        "send-time {unprojected_send}"
    );
    assert_server_tools(&unprojected_send, "unprojected send");
}
