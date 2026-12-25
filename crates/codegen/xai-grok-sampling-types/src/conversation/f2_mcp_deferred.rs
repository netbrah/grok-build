//! Eligible-row wire pins for hosted MCP namespaces.
//! Selection lives in chat-state. These tests drive the Responses encoder
//! with the specs selection emits, plus replay and the body-site guard.

use super::responses::{conversation_item_to_input_items, responses_route_body};
use super::*;
use crate::{ApiBackend, ResponsesReplayDialect, SamplingConfig, ToolSearchMode};
use serde_json::{Value, json};

fn spec(name: &str, exposure: ToolExposure, namespace: Option<&str>) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: Some(format!("{name} description")),
        parameters: json!({"type": "object", "properties": {}}),
        exposure,
        namespace: namespace.map(str::to_owned),
    }
}

fn eligible_request(tools: Vec<ToolSpec>) -> ConversationRequest {
    ConversationRequest {
        items: vec![ConversationItem::user("pin")],
        tools,
        hosted_tools: vec![HostedTool::WebSearch { options: None }],
        search_admission: Some(SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: true,
        }),
        tool_search: ToolSearchMode::Server,
        responses_dialect: Some(ResponsesReplayDialect::Codex),
        model: Some("gpt-oss-120b".to_owned()),
        ..Default::default()
    }
}

fn tool_array(body: &Value) -> &[Value] {
    body.get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn typed(tool: &Value) -> Option<&str> {
    tool.get("type").and_then(Value::as_str)
}

fn namespaces(body: &Value) -> Vec<&Value> {
    tool_array(body)
        .iter()
        .filter(|tool| typed(tool) == Some("namespace"))
        .collect()
}

fn assert_member_defers(namespace: &Value) {
    let members = namespace
        .get("tools")
        .and_then(Value::as_array)
        .expect("namespace tools");
    assert!(!members.is_empty(), "namespace has members");
    for member in members {
        assert_eq!(typed(member), Some("function"));
        assert_eq!(member.get("defer_loading"), Some(&Value::Bool(true)));
        assert!(member.get("function").is_none(), "member is a flat function object");
    }
}

fn two_server_tools() -> Vec<ToolSpec> {
    vec![
        spec("crm__list", ToolExposure::Deferred, Some("mcp__crm")),
        spec("crm__get", ToolExposure::Deferred, Some("mcp__crm")),
        spec("ops__ping", ToolExposure::Deferred, Some("mcp__ops")),
    ]
}

#[test]
fn eligible_row_emits_typed_namespaces_and_one_bare_declaration() {
    let body = responses_route_body(&eligible_request(two_server_tools()));
    let found = namespaces(&body);
    assert_eq!(found.len(), 2, "two servers, two namespace entries");
    let names: Vec<&str> = found
        .iter()
        .map(|ns| ns.get("name").and_then(Value::as_str).unwrap_or(""))
        .collect();
    assert_eq!(names, ["mcp__crm", "mcp__ops"]);
    for ns in &found {
        assert!(
            ns.get("defer_loading").is_none(),
            "namespace object has no defer_loading key: {ns}"
        );
        let server = ns
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| name.strip_prefix("mcp__"))
            .expect("mcp__ prefix");
        assert_eq!(
            ns.get("description").and_then(Value::as_str),
            Some(namespace_tools_description(server).as_str())
        );
        assert_member_defers(ns);
    }
    let crm_members: Vec<&str> = found
        .first()
        .and_then(|ns| ns.get("tools"))
        .and_then(Value::as_array)
        .expect("crm members")
        .iter()
        .filter_map(|member| member.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(crm_members, ["list", "get"]);
    let declarations: Vec<&Value> = tool_array(&body)
        .iter()
        .filter(|tool| typed(tool) == Some("tool_search"))
        .collect();
    assert_eq!(declarations.len(), 1);
    assert_eq!(declarations.first().copied(), Some(&json!({"type": "tool_search"})));
    assert!(
        tool_array(&body)
            .iter()
            .all(|tool| typed(tool) != Some("mcp")),
        "never type:mcp"
    );
}

#[test]
fn gpt_oss_slug_hydrates_to_the_codex_family() {
    assert!(matches!(
        crate::catalog_family("gpt-oss-120b"),
        crate::CatalogFamily::OpenAi
    ));
    assert_eq!(
        ResponsesReplayDialect::for_model_family(Some(crate::ModelFamily::Codex)),
        ResponsesReplayDialect::Codex
    );
    assert_eq!(
        ResponsesReplayDialect::for_model_family(Some("STRICT".into())),
        ResponsesReplayDialect::Other
    );
    assert_eq!(
        ResponsesReplayDialect::for_model_family(None),
        ResponsesReplayDialect::Xai
    );
}

#[test]
fn zero_deferred_members_emit_no_declaration() {
    let tools = vec![
        spec("search_tool", ToolExposure::Immediate, None),
        spec("use_tool", ToolExposure::Immediate, None),
        spec("read_file", ToolExposure::Immediate, None),
    ];
    let body = responses_route_body(&eligible_request(tools));
    assert!(namespaces(&body).is_empty());
    assert!(
        tool_array(&body)
            .iter()
            .all(|tool| typed(tool) != Some("tool_search"))
    );
    let names: Vec<&str> = tool_array(&body)
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    assert!(names.contains(&"search_tool") && names.contains(&"use_tool"));
}

#[test]
fn namespaced_member_keeps_a_hosted_bare_name() {
    let tools = vec![spec(
        "crm__web_search",
        ToolExposure::Deferred,
        Some("mcp__crm"),
    )];
    let body = responses_route_body(&eligible_request(tools));
    let found = namespaces(&body);
    assert_eq!(found.len(), 1);
    let member_name = found
        .first()
        .and_then(|ns| ns.get("tools"))
        .and_then(Value::as_array)
        .and_then(|members| members.first())
        .and_then(|member| member.get("name"))
        .and_then(Value::as_str);
    assert_eq!(member_name, Some("web_search"));
    assert!(
        tool_array(&body)
            .iter()
            .any(|tool| typed(tool) == Some("web_search"))
    );
}

#[test]
fn tool_choice_function_of_an_emitted_member_becomes_required() {
    let mut member = eligible_request(two_server_tools());
    member.tool_choice = Some(ConversationToolChoice::Function("crm__list".to_owned()));
    let mut required = eligible_request(two_server_tools());
    required.tool_choice = Some(ConversationToolChoice::Required);
    let member_body = responses_route_body(&member);
    let required_body = responses_route_body(&required);
    assert_eq!(member_body.get("tool_choice"), required_body.get("tool_choice"));

    let mut other = eligible_request(two_server_tools());
    other.tool_choice = Some(ConversationToolChoice::Function("read_file".to_owned()));
    let mut plain = eligible_request(two_server_tools());
    plain.tool_choice = Some(ConversationToolChoice::Function("read_file".to_owned()));
    plain.responses_dialect = Some(ResponsesReplayDialect::Xai);
    plain.tools.iter_mut().for_each(|tool| tool.namespace = None);
    let other_body = responses_route_body(&other);
    let plain_body = responses_route_body(&plain);
    assert_ne!(other_body.get("tool_choice"), required_body.get("tool_choice"));
    assert_eq!(other_body.get("tool_choice"), plain_body.get("tool_choice"));

    let mut ineligible = eligible_request(vec![spec(
        "crm__list",
        ToolExposure::Immediate,
        None,
    )]);
    ineligible.responses_dialect = Some(ResponsesReplayDialect::Other);
    ineligible.tool_search = ToolSearchMode::Server;
    ineligible.tool_choice = Some(ConversationToolChoice::Function("crm__list".to_owned()));
    let mut kept = ineligible.clone();
    kept.tool_choice = Some(ConversationToolChoice::Function("crm__list".to_owned()));
    let ineligible_body = responses_route_body(&ineligible);
    assert_eq!(
        ineligible_body.get("tool_choice"),
        responses_route_body(&kept).get("tool_choice")
    );
    assert_ne!(
        ineligible_body.get("tool_choice"),
        required_body.get("tool_choice")
    );
}

#[test]
fn replay_keeps_the_stored_call_and_flat_wires_requalify() {
    let stored = ToolCall {
        namespace: Some("mcp__crm".to_owned()),
        id: "call-1".into(),
        name: "list".to_owned(),
        arguments: "{}".into(),
    };
    let item = ConversationItem::assistant_tool_calls(vec![stored.clone()]);
    let inputs = conversation_item_to_input_items(&item);
    let encoded = serde_json::to_value(&inputs).expect("responses input");
    let encoded_text = encoded.to_string();
    assert!(encoded_text.contains("\"name\":\"list\""));
    assert!(encoded_text.contains("\"namespace\":\"mcp__crm\""));
    assert!(!encoded_text.contains("crm__list"));
    match &item {
        ConversationItem::Assistant(assistant) => {
            let call = assistant.tool_calls.first().expect("stored call");
            assert_eq!(call.name, "list");
            assert_eq!(call.namespace.as_deref(), Some("mcp__crm"));
        }
        _ => panic!("assistant item"),
    }

    // A tool_use with no following tool_result is stripped by Messages
    // adjacency cleanup, so the pair has to stay intact for the projected
    // name to reach the body.
    let messages = build_messages_request(&ConversationRequest {
        items: vec![
            item.clone(),
            ConversationItem::tool_result("call-1", "ok"),
        ],
        ..Default::default()
    });
    let messages_text = serde_json::to_string(&messages).expect("messages");
    assert!(messages_text.contains("crm__list"));
    assert!(!messages_text.contains("mcp__crm"));

    let chat = super::chat_completions::conversation_item_to_chat_message(item);
    let chat_text = serde_json::to_string(&chat).expect("chat");
    assert!(chat_text.contains("crm__list"));
    assert!(!chat_text.contains("mcp__crm"));

    assert_eq!(
        project_stored_tool_call_name(Some("mcp__crm"), "list"),
        "crm__list"
    );
    assert_eq!(
        project_stored_tool_call_name(Some("not-mcp"), "list"),
        "list"
    );
    // `mcp__nope` is a well-formed namespace; the catalog key is `nope__list`.
    // An unknown namespace (no `mcp__` prefix) or an illegal segment does not
    // resolve, and the flat wire keeps the bare name.
    assert_eq!(
        executed_catalog_key(Some("mcp__nope"), "list").as_deref(),
        Some("nope__list")
    );
    assert_eq!(executed_catalog_key(Some("vendor__crm"), "list"), None);
    assert_eq!(executed_catalog_key(Some("mcp__bad.server"), "list"), None);
    assert_eq!(
        project_stored_tool_call_name(Some("mcp__bad.server"), "list"),
        "list"
    );
}

#[test]
#[should_panic(expected = "namespaced MCP tools require responses_dialect Codex")]
fn namespaced_tools_without_codex_dialect_trip_the_body_guard() {
    let mut request = eligible_request(two_server_tools());
    request.responses_dialect = None;
    debug_assert_namespaced_tools_are_codex(&request);
}

#[test]
fn sampling_config_skips_responses_dialect_and_absent_namespace() {
    let config = SamplingConfig {
        model: "gpt-oss-120b".to_owned(),
        api_backend: ApiBackend::Responses,
        tool_search: ToolSearchMode::Client,
        responses_dialect: Some(ResponsesReplayDialect::Codex),
        ..Default::default()
    };
    let encoded = serde_json::to_value(&config).expect("config");
    assert!(encoded.get("responses_dialect").is_none());
    let tool = spec("crm__list", ToolExposure::Immediate, None);
    let tool_json = serde_json::to_value(&tool).expect("tool");
    assert!(tool_json.get("namespace").is_none());
}
