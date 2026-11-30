//! Encoder pins for hosted tool search unit 3.
//!
//! A server `tool_search_call` / `tool_search_output` is stored with the
//! response fields the provider sent and replayed through the input-param
//! allow-list. `created_by` on either half is the measured 400. A function
//! loaded by that output keeps `namespace`. A server item has no client
//! `tool_search_output` after it.
//!
//! `FORMAL_TRACE_OUT`, when set, receives one JSONL line per history before
//! the assertions. `FORMAL_MUTANT_OUT` receives the one-round body with
//! `created_by` put back on the call, then on the output, so
//! `check-trace.mjs` fails `U3.ReplayStripsResponseOnly`.

use super::responses::responses_route_body;
use super::*;
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;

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

fn server_output(id: &str, tools: Vec<Value>) -> Value {
    json!({
        "id": id,
        "call_id": null,
        "execution": "server",
        "status": "completed",
        "tools": tools,
        "type": "tool_search_output",
        "created_by": "server",
        "tools_dropped": ["internal_only"]
    })
}

fn tool_call(id: &str, name: &str, namespace: Option<&str>) -> ToolCall {
    ToolCall {
        namespace: namespace.map(str::to_owned),
        id: Arc::<str>::from(id),
        name: name.to_owned(),
        arguments: Arc::<str>::from(r#"{"order_id":"7"}"#),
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
        ToolSpec {
            name: "eager_fn".into(),
            description: Some("Declared on every turn.".into()),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            exposure: ToolExposure::Immediate,
        
            namespace: None,
        },
    ];
    request
}

fn one_round() -> ConversationRequest {
    server_request(vec![
        ConversationItem::user("when does order 7 ship?"),
        disc(server_call("tsc_round1")),
        disc(server_output(
            "tso_round1",
            vec![loaded_tool("lookup_shipping_eta")],
        )),
        ConversationItem::assistant_tool_calls(vec![
            tool_call("call_eta", "lookup_shipping_eta", Some("mcp__orders")),
            tool_call("call_eager", "eager_fn", None),
        ]),
        ConversationItem::tool_result("call_eta", "ships Friday"),
        ConversationItem::tool_result("call_eager", "ok"),
    ])
}

fn injected_row() -> ConversationRequest {
    server_request(vec![
        ConversationItem::user("when does order 7 ship?"),
        disc(server_call("tsc_injected")),
        ConversationItem::system("harness-injected row"),
        disc(server_output(
            "tso_injected",
            vec![loaded_tool("lookup_shipping_eta")],
        )),
        ConversationItem::assistant_tool_calls(vec![tool_call(
            "call_eta_inj",
            "lookup_shipping_eta",
            Some("mcp__orders"),
        )]),
        ConversationItem::tool_result("call_eta_inj", "ships Friday"),
    ])
}

fn two_rounds() -> ConversationRequest {
    server_request(vec![
        ConversationItem::user("status and eta"),
        disc(server_call("tsc_a")),
        disc(server_output(
            "tso_a",
            vec![loaded_tool("lookup_shipping_eta")],
        )),
        disc(server_call("tsc_b")),
        disc(server_output(
            "tso_b",
            vec![loaded_tool("lookup_order_status")],
        )),
        ConversationItem::assistant_tool_calls(vec![
            tool_call("call_eta_2", "lookup_shipping_eta", Some("mcp__orders")),
            tool_call("call_status", "lookup_order_status", Some("mcp__orders")),
        ]),
        ConversationItem::tool_result("call_eta_2", "ships Friday"),
        ConversationItem::tool_result("call_status", "in transit"),
    ])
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

fn response_of(output: Vec<Value>) -> crate::rs::Response {
    serde_json::from_value(json!({
        "id": "resp_u3",
        "object": "response",
        "created_at": 0u64,
        "status": "completed",
        "model": "gpt-6.1-sol",
        "output": output,
    }))
    .expect("0.42.1 models this response shape")
}

fn bare_server_output() -> Value {
    json!({
        "id": "tso_u3",
        "type": "tool_search_output",
        "status": "completed",
        "execution": "server",
        "tools": [{"type": "function", "name": "lookup_shipping_eta"}]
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

fn trace_line(body: &Value) -> String {
    serde_json::to_string(&json!({
        "wire": "responses",
        "mode": "server",
        "deferred": ["lookup_shipping_eta", "lookup_order_status"],
        "allow_list": true,
        "body": body,
    }))
    .expect("trace line")
}

fn stamp_created_by(body: &Value, item_type: &str) -> Value {
    let mut stamped = body.clone();
    let Some(input) = stamped.get_mut("input").and_then(Value::as_array_mut) else {
        return stamped;
    };
    for item in input.iter_mut() {
        if item.get("type").and_then(Value::as_str) == Some(item_type)
            && let Some(object) = item.as_object_mut()
        {
            object.insert("created_by".to_owned(), Value::String("server".to_owned()));
        }
    }
    stamped
}

fn assert_no_created_by(body: &Value, label: &str) {
    for (index, item) in input_of(body).iter().enumerate() {
        assert!(
            item.get("created_by").is_none(),
            "{label} input[{index}] replayed created_by: {item}"
        );
    }
}

fn assert_server_declaration(body: &Value, label: &str) {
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

fn assert_no_client_answer(body: &Value, label: &str) {
    for item in input_of(body) {
        if item.get("type").and_then(Value::as_str) == Some("tool_search_output") {
            assert_eq!(
                item.get("execution").and_then(Value::as_str),
                Some("server"),
                "{label} client tool_search_output: {item}"
            );
        }
    }
}

fn function_call<'a>(body: &'a Value, name: &str) -> &'a Value {
    input_of(body)
        .iter()
        .find(|item| {
            item.get("type").and_then(Value::as_str) == Some("function_call")
                && item.get("name").and_then(Value::as_str) == Some(name)
        })
        .unwrap_or_else(|| panic!("missing function_call {name}"))
}

fn assert_loaded_namespace(body: &Value, name: &str) {
    assert_eq!(
        function_call(body, name)
            .get("namespace")
            .and_then(Value::as_str),
        Some("mcp__orders"),
        "{name} lost namespace while a server output loaded it"
    );
}

fn assert_storage_keeps_response_only(request: &ConversationRequest) {
    let mut calls = 0usize;
    let mut outputs = 0usize;
    for item in request.items.iter().filter_map(ConversationItem::discovery) {
        let replay = item.responses_replay_value();
        assert!(replay.get("created_by").is_none(), "{replay}");
        assert!(replay.get("tools_dropped").is_none(), "{replay}");
        match item.kind() {
            tool_search::ToolSearchKind::Call => {
                calls += 1;
                assert_eq!(
                    item.raw().get("created_by").and_then(Value::as_str),
                    Some("server")
                );
                assert!(
                    replay.get("call_id").is_some(),
                    "a stored null call_id stays on the wire: {replay}"
                );
            }
            tool_search::ToolSearchKind::Output => {
                outputs += 1;
                assert!(item.raw().get("created_by").is_some());
                assert!(item.raw().get("tools_dropped").is_some());
                let nested = replay
                    .get("tools")
                    .and_then(Value::as_array)
                    .and_then(|tools| tools.first());
                assert_eq!(
                    nested.and_then(|tool| tool.get("output_schema")),
                    Some(&Value::Null),
                    "nested output_schema null is schema-valid and stays: {replay}"
                );
            }
            _ => panic!("responses fixture"),
        }
    }
    assert!(calls >= 1 && outputs >= 1, "call {calls} output {outputs}");
}

/// `created_by: "server"` on a `tool_search_call` survives SDK decode (the
/// field is modelled) and must be absent on the Codex splice. This is the
/// call-half live 400.
#[test]
fn server_tool_search_call_replay_omits_created_by() {
    let call = json!({
        "id": "tsc_u3",
        "type": "tool_search_call",
        "status": "completed",
        "arguments": {"paths": ["lookup_shipping_eta"]},
        "execution": "server",
        "created_by": "server"
    });
    let items = response_to_conversation_items(response_of(vec![call, bare_server_output()]))
        .expect("pair decodes");
    let stored = items
        .iter()
        .filter_map(ConversationItem::discovery)
        .next()
        .expect("call carrier");
    assert_eq!(
        stored.raw().get("created_by").and_then(Value::as_str),
        Some("server"),
        "storage keeps the response field"
    );
    let replay = ConversationRequest::from_items(items)
        .raw_responses_input_replacements(ResponsesReplayDialect::Codex);
    let spliced = replay
        .iter()
        .find(|row| row.value.get("type").and_then(Value::as_str) == Some("tool_search_call"))
        .expect("call splice");
    assert!(
        spliced.value.get("created_by").is_none(),
        "created_by on tool_search_call is the measured 400: {}",
        spliced.value
    );
    assert_eq!(
        spliced.value.get("execution").and_then(Value::as_str),
        Some("server")
    );
}

/// Same 400 on the output half, as its own case. The call half in this
/// response has no `created_by`, so a call-only strip would not go green.
#[test]
fn server_tool_search_output_replay_omits_created_by() {
    let call = json!({
        "id": "tsc_u3_out",
        "type": "tool_search_call",
        "status": "completed",
        "arguments": {"paths": ["lookup_shipping_eta"]},
        "execution": "server"
    });
    let output = json!({
        "id": "tso_u3_out",
        "type": "tool_search_output",
        "status": "completed",
        "execution": "server",
        "tools": [{"type": "function", "name": "lookup_shipping_eta"}],
        "created_by": "server"
    });
    let items =
        response_to_conversation_items(response_of(vec![call, output])).expect("pair decodes");
    let stored = items
        .iter()
        .filter_map(ConversationItem::discovery)
        .nth(1)
        .expect("output carrier");
    assert_eq!(
        stored.raw().get("created_by").and_then(Value::as_str),
        Some("server")
    );
    let replay = ConversationRequest::from_items(items)
        .raw_responses_input_replacements(ResponsesReplayDialect::Codex);
    let spliced = replay
        .iter()
        .find(|row| row.value.get("type").and_then(Value::as_str) == Some("tool_search_output"))
        .expect("output splice");
    assert!(
        spliced.value.get("created_by").is_none(),
        "created_by on tool_search_output is the measured 400: {}",
        spliced.value
    );
    assert!(spliced.value.get("tools").is_some(), "{}", spliced.value);
}

/// Pin, already green before this unit. `FunctionToolCall` (the
/// `OutputItem::FunctionCall` variant) has no `created_by` field, so the SDK
/// drops the key at deserialize. Replay rebuilds the item from `ToolCall`
/// and never had a strip pass. `FunctionToolCallResource` does carry the
/// field and is not this variant.
#[test]
fn function_call_created_by_is_absent_on_replay_without_a_strip_pass() {
    let function_call_item = json!({
        "type": "function_call",
        "call_id": "call_eta",
        "name": "lookup_shipping_eta",
        "arguments": "{\"order_id\":\"7\"}",
        "namespace": "mcp__orders",
        "created_by": "server",
        "status": "completed"
    });
    let mut items = response_to_conversation_items(response_of(vec![
        json!({
            "id": "tsc_fc",
            "type": "tool_search_call",
            "status": "completed",
            "arguments": {"paths": ["lookup_shipping_eta"]},
            "execution": "server"
        }),
        bare_server_output(),
        function_call_item,
    ]))
    .expect("decodes");
    items.push(ConversationItem::tool_result("call_eta", "ships Friday"));
    let body = encoded(&server_request(items));
    let replayed = function_call(&body, "lookup_shipping_eta");
    assert!(
        replayed.get("created_by").is_none(),
        "function_call replay: {replayed}"
    );
    assert_eq!(
        replayed.get("namespace").and_then(Value::as_str),
        Some("mcp__orders")
    );
}

/// Green on this base: the typed replay copies `ToolCall.namespace`. Dropping
/// that copy, while the server output that loaded the name is still in the
/// input, is the measured namespace 400. `eager_fn` is not in that output's
/// `tools` and stays exempt.
#[test]
fn namespace_survives_when_server_output_loaded_the_function() {
    let body = encoded(&one_round());
    assert_loaded_namespace(&body, "lookup_shipping_eta");
    assert!(
        function_call(&body, "eager_fn").get("namespace").is_none(),
        "eager function is exempt"
    );
    let loaded = input_of(&body).iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("tool_search_output")
            && item
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|tool| tool.get("name").and_then(Value::as_str) == Some("lookup_shipping_eta"))
    });
    assert!(loaded, "the loading output is in the same input");
}

/// Server discovery on `Other` and `Xai` stays the bounded placeholder.
/// What a server pair encodes to on those dialects is unproven.
#[test]
fn server_pair_splices_nothing_on_other_and_xai() {
    let request = one_round();
    for dialect in [ResponsesReplayDialect::Other, ResponsesReplayDialect::Xai] {
        assert!(
            request.raw_responses_input_replacements(dialect).is_empty(),
            "{dialect:?} spliced a server pair"
        );
    }
    let body = responses_route_body(&request);
    for item in input_of(&body) {
        let kind = item.get("type").and_then(Value::as_str);
        assert!(
            kind != Some("tool_search_call") && kind != Some("tool_search_output"),
            "typed placeholder leaked a discovery item: {item}"
        );
    }
}

#[test]
fn u3_server_replay_strips_response_only_and_keeps_namespace() {
    let histories = [
        ("one round", one_round()),
        ("injected row", injected_row()),
        ("two rounds", two_rounds()),
    ];
    let bodies: Vec<(&str, Value)> = histories
        .iter()
        .map(|(label, request)| (*label, encoded(request)))
        .collect();
    let lines: Vec<String> = bodies.iter().map(|(_, body)| trace_line(body)).collect();
    let one = bodies
        .iter()
        .find(|(label, _)| *label == "one round")
        .map(|(_, body)| body.clone())
        .expect("one round");
    let mutant = vec![
        trace_line(&stamp_created_by(&one, "tool_search_call")),
        trace_line(&stamp_created_by(&one, "tool_search_output")),
    ];
    write_lines("FORMAL_TRACE_OUT", &lines);
    write_lines("FORMAL_MUTANT_OUT", &mutant);

    for (label, request) in &histories {
        assert_storage_keeps_response_only(request);
        let body = encoded(request);
        assert_no_created_by(&body, label);
        assert_server_declaration(&body, label);
        assert_no_client_answer(&body, label);
        assert_loaded_namespace(&body, "lookup_shipping_eta");
    }
    assert_loaded_namespace(&bodies[2].1, "lookup_order_status");
    let eager = function_call(&bodies[0].1, "eager_fn");
    assert!(eager.get("namespace").is_none());

    let injected = input_of(&bodies[1].1);
    let call_at = injected
        .iter()
        .position(|item| item.get("type").and_then(Value::as_str) == Some("tool_search_call"))
        .expect("call");
    let output_at = injected
        .iter()
        .position(|item| item.get("type").and_then(Value::as_str) == Some("tool_search_output"))
        .expect("output");
    let row_at = injected
        .iter()
        .position(|item| item.to_string().contains("harness-injected row"))
        .expect("injected row");
    assert!(
        call_at < row_at && row_at < output_at,
        "stored order keeps the injected row between the halves: call {call_at} row {row_at} output {output_at}"
    );

    let two = input_of(&bodies[2].1);
    let kinds: Vec<&str> = two
        .iter()
        .filter_map(|item| item.get("type").and_then(Value::as_str))
        .filter(|kind| *kind == "tool_search_call" || *kind == "tool_search_output")
        .collect();
    assert_eq!(
        kinds,
        [
            "tool_search_call",
            "tool_search_output",
            "tool_search_call",
            "tool_search_output"
        ]
    );
}
