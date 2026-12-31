//! M2 tool search on Messages acceptance tests (#1, #2, #6, #10, #11, #12, #21, #22, #24).

use std::sync::Arc;

use serde_json::{Value, json};

use crate::conversation::messages::build_messages_request;
use crate::conversation::projection::{
    Boundary, DropReason, TargetRoute, project_switch_history,
};
use crate::conversation::tool_search::{
    ToolSearchItem, ToolSearchKind, classify_messages_client_search_calls,
};
use crate::conversation::{
    ConversationItem, ConversationRequest, ResponsesReplayDialect, SearchAdmission,
    TOOL_SEARCH_CARRIER_NAME, ToolCall, ToolExposure, ToolSpec,
    repair_dangling_tool_calls_stamped,
};
use crate::messages::{ContentBlock, MessageContent, MessageRole, ToolParam, ToolResultContent, ToolServer};
use crate::{ApiBackend, DanglingToolCallReason, ToolSearchMode};

fn sample_spec(name: &str, exposure: ToolExposure) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: Some(format!("{name} description")),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" }
            }
        }),
        exposure,
        namespace: None,
    }
}

fn route_for(backend: ApiBackend, admitted: bool) -> TargetRoute {
    let boundary = match backend {
        ApiBackend::Messages => Boundary::Vertex,
        _ => Boundary::AzStrict,
    };
    TargetRoute::new(
        backend,
        boundary,
        SearchAdmission {
            supports_search_tool: admitted,
            has_searchable_tools: admitted,
        },
    )
}

fn responses_client_call(call_id: &str) -> ConversationItem {
    ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(json!({
            "type": "tool_search_call",
            "id": format!("tsc_{call_id}"),
            "call_id": call_id,
            "status": "completed",
            "execution": "client",
            "arguments": { "query": "lookup_shipping_eta", "limit": 5 }
        }))
        .expect("valid client call"),
    }
}

fn responses_client_output(call_id: &str, with_id: bool) -> ConversationItem {
    let mut raw = json!({
        "type": "tool_search_output",
        "call_id": call_id,
        "status": "completed",
        "execution": "client",
        "tools": [{
            "type": "function",
            "name": "lookup_shipping_eta",
            "description": "Look up shipping ETA",
            "parameters": { "type": "object", "properties": {} }
        }]
    });
    if with_id {
        if let Some(obj) = raw.as_object_mut() {
            obj.insert("id".to_owned(), json!(format!("tso_{call_id}")));
        }
    }
    ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(raw).expect("valid client output"),
    }
}

fn responses_hosted_pair() -> (ConversationItem, ConversationItem) {
    let call = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(json!({
            "type": "tool_search_call",
            "id": "tsc_hosted",
            "call_id": "call_hosted",
            "status": "completed",
            "execution": "server",
            "arguments": { "query": "shipping" }
        }))
        .expect("valid hosted call"),
    };
    let output = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(json!({
            "type": "tool_search_output",
            "id": "tso_hosted",
            "call_id": "call_hosted",
            "status": "completed",
            "execution": "server",
            "tools": []
        }))
        .expect("valid hosted output"),
    };
    (call, output)
}

fn messages_hosted_pair() -> (ConversationItem, ConversationItem) {
    let call = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(json!({
            "type": "server_tool_use",
            "id": "srvtoolu_1",
            "name": "tool_search_tool_bm25",
            "input": { "query": "shipping" }
        }))
        .expect("valid server_tool_use"),
    };
    let output = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(json!({
            "type": "tool_search_tool_result",
            "tool_use_id": "srvtoolu_1",
            "content": {
                "type": "tool_search_tool_search_result",
                "tool_references": [{ "tool_name": "lookup_shipping_eta" }]
            }
        }))
        .expect("valid tool_search_tool_result"),
    };
    (call, output)
}

fn m2_client_call(call_id: &str) -> ConversationItem {
    ConversationItem::Discovery {
        item: ToolSearchItem::client_call(
            call_id,
            json!({ "query": "lookup_shipping_eta", "max_results": 5 }),
        ),
    }
}

fn m2_client_output(call_id: &str, with_hit: bool) -> ConversationItem {
    let tools = if with_hit {
        vec![json!({
            "type": "function",
            "name": "lookup_shipping_eta",
            "description": "Look up shipping ETA",
            "parameters": { "type": "object", "properties": {} }
        })]
    } else {
        Vec::new()
    };
    ConversationItem::Discovery {
        item: ToolSearchItem::client_answer(call_id, tools),
    }
}

/// Acceptance #1: config accepts Client on Messages, opens admission, keeps Server+Interactions rejected,
/// and leaves legacy flag mapping unchanged (Messages -> Server, off -> Off).
#[test]
fn tool_search_client_accepted_on_messages() {
    assert!(
        ToolSearchMode::Client
            .reject_unsupported("claude-m2", ApiBackend::Messages)
            .is_ok(),
        "Messages + Client must be accepted"
    );
    assert!(
        ToolSearchMode::Client.legacy_admission_bit(ApiBackend::Messages),
        "Messages + Client must open the admission bit"
    );
    let specs = vec![sample_spec("search_tool", ToolExposure::default())];
    let admission = SearchAdmission::for_row(
        ToolSearchMode::Client.legacy_admission_bit(ApiBackend::Messages),
        &specs,
    );
    assert!(admission.admitted(), "Messages client row must be admitted");
    assert!(
        ToolSearchMode::Server
            .reject_unsupported("gemini-int", ApiBackend::Interactions)
            .is_err(),
        "Server + Interactions must stay rejected"
    );
    assert_eq!(
        ToolSearchMode::from_legacy_flag(true, ApiBackend::Messages),
        ToolSearchMode::Server,
        "legacy supports_search_tool on Messages must still resolve to Server"
    );
    assert_eq!(
        ToolSearchMode::from_legacy_flag(false, ApiBackend::Messages),
        ToolSearchMode::Off,
        "baked/off rows stay Off"
    );
}

/// Acceptance #2: C1 pure post-commit classifier splits `search_tool` into a client Discovery Call
/// placed before the trailing Assistant, preserving `toolu_` call_id and omitting `id`.
#[test]
fn m2_classify_post_commit_splits_carrier() {
    let search_call = ToolCall {
        namespace: None,
        id: Arc::from("toolu_01search"),
        name: TOOL_SEARCH_CARRIER_NAME.to_owned(),
        arguments: Arc::from(r#"{"query":"select:lookup_shipping_eta","max_results":3}"#),
    };
    let ordinary_call = ToolCall {
        namespace: None,
        id: Arc::from("toolu_02read"),
        name: "read_file".to_owned(),
        arguments: Arc::from(r#"{"path":"README.md"}"#),
    };
    let input_items = vec![ConversationItem::assistant_tool_calls(vec![
        search_call.clone(),
        ordinary_call.clone(),
    ])];

    // On Client mode: carrier split into Discovery Call BEFORE Assistant, no `id` key, ordinary untouched.
    let (classified, ordinary) =
        classify_messages_client_search_calls(input_items.clone(), ToolSearchMode::Client);
    assert_eq!(classified.len(), 2, "Discovery Call before Assistant");
    let first = classified.first().expect("first item");
    let discovery = first.discovery().expect("first item must be Discovery Call");
    assert_eq!(discovery.kind(), ToolSearchKind::Call);
    assert!(discovery.is_client_call());
    assert_eq!(discovery.call_id(), Some("toolu_01search"));
    assert!(
        discovery.id().is_none() && discovery.raw().get("id").is_none(),
        "M2 Call must store no `id` key: {}",
        discovery.raw()
    );
    assert_eq!(discovery.query(), Some("select:lookup_shipping_eta"));
    assert_eq!(discovery.limit(), Some(3));
    let second = classified.get(1).expect("second item");
    match second {
        ConversationItem::Assistant(a) => {
            assert_eq!(a.tool_calls.len(), 1);
            assert_eq!(a.tool_calls.first().map(|c| c.id.as_ref()), Some("toolu_02read"));
        }
        other => panic!("expected trailing Assistant, got {other:?}"),
    }
    assert_eq!(ordinary.len(), 1);
    assert_eq!(ordinary.first().map(|c| c.id.as_ref()), Some("toolu_02read"));

    // On Off and Server rows: unchanged.
    for mode in [ToolSearchMode::Off, ToolSearchMode::Server] {
        let (unchanged_items, unchanged_calls) =
            classify_messages_client_search_calls(input_items.clone(), mode);
        assert_eq!(unchanged_items.len(), 1, "{mode:?} must not classify");
        assert!(unchanged_items.first().and_then(ConversationItem::discovery).is_none());
        assert_eq!(unchanged_calls.len(), 2, "{mode:?} keeps both calls ordinary");
    }
}

/// Acceptance #6: C4 zero-hit client Output on an admitted Messages row encodes as a paired text
/// `tool_result`, never taking the degraded text-summary arm.
#[test]
fn m2_zero_hit_is_paired_text_result() {
    let items = vec![
        ConversationItem::user("find nonexistent tool"),
        m2_client_call("toolu_zero_1"),
        ConversationItem::assistant(""),
        m2_client_output("toolu_zero_1", false),
    ];
    let tools = vec![
        sample_spec(TOOL_SEARCH_CARRIER_NAME, ToolExposure::default()),
        sample_spec("lookup_shipping_eta", ToolExposure::Deferred),
    ];
    let mut req = ConversationRequest::from_items(items).with_tools(tools);
    req.tool_search = ToolSearchMode::Client;
    req.search_admission = Some(SearchAdmission::for_row(true, &req.tools));

    let body = build_messages_request(&req);
    let mut saw_tool_use = false;
    let mut saw_paired_text_result = false;
    let mut saw_degraded_summary = false;
    for msg in body.messages() {
        if let MessageContent::Blocks(blocks) = &msg.content {
            for block in blocks {
                match (msg.role, block) {
                    (MessageRole::Assistant, ContentBlock::ToolUse { id, name, .. })
                        if id == "toolu_zero_1" && name == TOOL_SEARCH_CARRIER_NAME =>
                    {
                        saw_tool_use = true;
                    }
                    (
                        MessageRole::User,
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content: ToolResultContent::Text(text),
                            is_error: false,
                            ..
                        },
                    ) if tool_use_id == "toolu_zero_1" && !text.is_empty() => {
                        saw_paired_text_result = true;
                    }
                    (_, ContentBlock::Text { text, .. })
                        if text.contains("[tool_search results]") =>
                    {
                        saw_degraded_summary = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(saw_tool_use, "zero-hit pair must keep its tool_use: {body:#?}");
    assert!(
        saw_paired_text_result,
        "zero-hit Output must encode as paired text tool_result: {body:#?}"
    );
    assert!(
        !saw_degraded_summary,
        "zero-hit Output must NOT take the degrade arm: {body:#?}"
    );
}

/// Acceptance #10: C7 client row emits no hosted bm25 server tool, while server row still does;
/// deferred tools still carry `defer_loading: true` on client rows.
#[test]
fn m2_client_row_no_bm25() {
    let tools = vec![
        sample_spec(TOOL_SEARCH_CARRIER_NAME, ToolExposure::default()),
        sample_spec("lookup_shipping_eta", ToolExposure::Deferred),
    ];

    let mut client_req =
        ConversationRequest::from_items(vec![ConversationItem::user("hi")]).with_tools(tools.clone());
    client_req.tool_search = ToolSearchMode::Client;
    client_req.server_tools = Some(vec![
        "tool_search_tool_bm25_20251119".to_owned(),
        "tool_search_tool_regex_20251119".to_owned(),
    ]);
    client_req.search_admission = Some(SearchAdmission::for_row(true, &client_req.tools));
    let client_body = build_messages_request(&client_req);
    let client_tools = client_body.tools().expect("tools emitted");
    assert!(
        !client_tools.iter().any(|t| matches!(
            t,
            ToolParam::Server(
                ToolServer::ToolSearchToolBm2520251119 { .. }
                    | ToolServer::ToolSearchToolRegex20251119 { .. }
            )
        )),
        "client row must emit no hosted tool_search server tool: {client_tools:#?}"
    );
    assert!(
        client_tools.iter().any(|t| matches!(
            t,
            ToolParam::Custom(c) if c.name == "lookup_shipping_eta" && c.defer_loading == Some(true)
        )),
        "deferred tools keep defer_loading: true on client rows"
    );

    let mut server_req =
        ConversationRequest::from_items(vec![ConversationItem::user("hi")]).with_tools(tools);
    server_req.tool_search = ToolSearchMode::Server;
    server_req.search_admission = Some(SearchAdmission::for_row(true, &server_req.tools));
    let server_body = build_messages_request(&server_req);
    let server_tools = server_body.tools().expect("server tools emitted");
    assert!(
        server_tools.iter().any(|t| matches!(
            t,
            ToolParam::Server(ToolServer::ToolSearchToolBm2520251119 { .. })
        )),
        "server row must still emit tool_search_tool_bm25"
    );
}

/// Acceptance #11a: C8 R->M keeps a complete adjacent client pair and drops hosted pairs.
#[test]
fn projection_keeps_complete_client_pair_r_to_m() {
    let (hosted_call, hosted_out) = responses_hosted_pair();
    let items = vec![
        ConversationItem::user("turn 1"),
        responses_client_call("call_r2m_1"),
        ConversationItem::assistant(""),
        responses_client_output("call_r2m_1", true),
        ConversationItem::user("turn 2"),
        hosted_call,
        hosted_out,
    ];
    let projected = project_switch_history(
        &items,
        "claude-m2",
        Boundary::Vertex,
        None,
        &route_for(ApiBackend::Messages, true),
    );
    let kept_discovery: Vec<_> = projected
        .items
        .iter()
        .filter_map(ConversationItem::discovery)
        .collect();
    assert_eq!(kept_discovery.len(), 2, "complete client pair kept R->M");
    assert_eq!(kept_discovery.first().and_then(|d| d.call_id()), Some("call_r2m_1"));
    assert_eq!(kept_discovery.get(1).and_then(|d| d.call_id()), Some("call_r2m_1"));
    let dropped_indices: Vec<usize> = projected.drops.iter().map(|d| d.index).collect();
    assert_eq!(dropped_indices, vec![5, 6], "hosted Responses pair dropped R->M");
    assert!(
        projected
            .drops
            .iter()
            .all(|d| d.reason == DropReason::ForeignHostedToolSearch)
    );
}

/// Acceptance #11b: C8 M->R keeps a complete adjacent client pair with original `toolu_` call_id,
/// emits no `id` key on the Codex splice, and drops hosted Messages pairs.
#[test]
fn projection_keeps_complete_client_pair_m_to_r_inline() {
    let (srv_call, srv_out) = messages_hosted_pair();
    let items = vec![
        ConversationItem::user("turn 1"),
        m2_client_call("toolu_m2r_1"),
        ConversationItem::assistant(""),
        m2_client_output("toolu_m2r_1", true),
        ConversationItem::user("turn 2"),
        srv_call,
        srv_out,
    ];
    let projected = project_switch_history(
        &items,
        "gpt-5.6-codex",
        Boundary::AzStrict,
        None,
        &route_for(ApiBackend::Responses, true),
    );
    let kept_discovery: Vec<_> = projected
        .items
        .iter()
        .filter_map(ConversationItem::discovery)
        .collect();
    assert_eq!(kept_discovery.len(), 2, "complete M2 pair kept M->R");
    assert_eq!(kept_discovery.first().and_then(|d| d.call_id()), Some("toolu_m2r_1"));
    assert_eq!(kept_discovery.get(1).and_then(|d| d.call_id()), Some("toolu_m2r_1"));
    let dropped_indices: Vec<usize> = projected.drops.iter().map(|d| d.index).collect();
    assert_eq!(dropped_indices, vec![5, 6], "hosted Messages pair dropped M->R");

    // Verify Codex splice emits no `id` key and preserves original `toolu_` call_id.
    let mut req = ConversationRequest::from_items(projected.items);
    req.tool_search = ToolSearchMode::Client;
    let replacements = req.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
    assert_eq!(replacements.len(), 2, "both M2 halves splice onto Codex Responses");
    for rep in &replacements {
        assert!(
            rep.value.get("id").is_none(),
            "M->R splice must carry no `id` key: {}",
            rep.value
        );
        assert_eq!(
            rep.value.get("call_id").and_then(Value::as_str),
            Some("toolu_m2r_1")
        );
    }
}

/// Acceptance #11c: binding condition 3 — M2 Calls and Outputs are stored with no `id` key.
#[test]
fn m2_items_stored_without_id() {
    let call = ToolSearchItem::client_call(
        "toolu_noid_1",
        json!({ "query": "deploy", "max_results": 4 }),
    );
    let output = ToolSearchItem::client_answer("toolu_noid_1", Vec::new());
    assert!(call.id().is_none() && call.raw().get("id").is_none());
    assert!(output.id().is_none() && output.raw().get("id").is_none());
    assert!(call.responses_replay_value().get("id").is_none());
    assert!(output.responses_replay_value().get("id").is_none());
}

/// Acceptance #12: C8+ lone Call, lone Output, or user-split pair never crosses families.
#[test]
fn cross_family_lone_half_dropped() {
    // R -> M: lone Call, lone Output, and User-split pair all drop.
    for items in [
        vec![ConversationItem::user("u"), responses_client_call("call_lone_1")],
        vec![ConversationItem::user("u"), responses_client_output("call_lone_2", true)],
        vec![
            ConversationItem::user("u"),
            responses_client_call("call_split_1"),
            ConversationItem::user("intervening user"),
            responses_client_output("call_split_1", true),
        ],
    ] {
        let projected = project_switch_history(
            &items,
            "claude-m2",
            Boundary::Vertex,
            None,
            &route_for(ApiBackend::Messages, true),
        );
        assert!(
            projected
                .items
                .iter()
                .all(|item| item.discovery().is_none()),
            "R->M must drop lone/split client halves: {:?}",
            projected.items
        );
    }

    // M -> R: lone Call, lone Output, and User-split pair all drop.
    for items in [
        vec![ConversationItem::user("u"), m2_client_call("toolu_lone_1")],
        vec![ConversationItem::user("u"), m2_client_output("toolu_lone_2", true)],
        vec![
            ConversationItem::user("u"),
            m2_client_call("toolu_split_1"),
            ConversationItem::user("intervening user"),
            m2_client_output("toolu_split_1", true),
        ],
    ] {
        let projected = project_switch_history(
            &items,
            "gpt-5.6-codex",
            Boundary::AzStrict,
            None,
            &route_for(ApiBackend::Responses, true),
        );
        assert!(
            projected
                .items
                .iter()
                .all(|item| item.discovery().is_none()),
            "M->R must drop lone/split M2 halves: {:?}",
            projected.items
        );
    }
}

/// Acceptance #21: C11 placement — with ordinary calls also dangling, C11 inserts Outputs first,
/// then synthetic ToolResults; D2 encodes the answer paired (not degraded text).
#[test]
fn c11_output_before_synthetic_results() {
    let mut history = vec![
        ConversationItem::user("search and read"),
        m2_client_call("toolu_c11_1"),
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: Arc::from("toolu_ord_1"),
            name: "read_file".to_owned(),
            arguments: Arc::from(r#"{"path":"a.rs"}"#),
        }]),
    ];
    let repaired = repair_dangling_tool_calls_stamped(&mut history, |_id, name| {
        (
            crate::synthetic_dangling_result_text(name, DanglingToolCallReason::UserCancelled),
            None,
        )
    });
    assert_eq!(repaired, 2, "one discovery Output + one ordinary ToolResult");
    assert!(
        matches!(
            history.get(3),
            Some(ConversationItem::Discovery { item })
                if item.is_client_output() && item.call_id() == Some("toolu_c11_1") && item.tools().is_empty()
        ),
        "index 3 must be zero-hit Output before synthetic ToolResult: {history:#?}"
    );
    assert!(
        matches!(
            history.get(4),
            Some(ConversationItem::ToolResult(tr)) if tr.tool_call_id == "toolu_ord_1"
        ),
        "index 4 must be synthetic ordinary ToolResult: {history:#?}"
    );

    // D2 encodes the repaired pair as paired tool_result (never degraded text).
    let tools = vec![
        sample_spec(TOOL_SEARCH_CARRIER_NAME, ToolExposure::default()),
        sample_spec("read_file", ToolExposure::default()),
    ];
    let mut req = ConversationRequest::from_items(history).with_tools(tools);
    req.tool_search = ToolSearchMode::Client;
    req.search_admission = Some(SearchAdmission::for_row(true, &req.tools));
    let body = build_messages_request(&req);
    let user_tr_ids: Vec<String> = body
        .messages()
        .iter()
        .filter(|m| m.role == MessageRole::User)
        .flat_map(|m| match &m.content {
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(
        user_tr_ids,
        vec!["toolu_c11_1".to_owned(), "toolu_ord_1".to_owned()],
        "Output paired before synthetic ToolResult in D2 user message: {body:#?}"
    );
}

/// Acceptance #22: negative test documenting why C11 must NOT insert in call order (R(A) before O(C)
/// degrades the discovery answer to text in D2).
#[test]
fn c11_not_call_order() {
    let call_order_history = vec![
        ConversationItem::user("search and read"),
        m2_client_call("toolu_co_1"),
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: Arc::from("toolu_ord_co"),
            name: "read_file".to_owned(),
            arguments: Arc::from(r#"{"path":"a.rs"}"#),
        }]),
        ConversationItem::tool_result("toolu_ord_co", "cancelled"),
        m2_client_output("toolu_co_1", false),
    ];
    let tools = vec![
        sample_spec(TOOL_SEARCH_CARRIER_NAME, ToolExposure::default()),
        sample_spec("read_file", ToolExposure::default()),
    ];
    let mut req = ConversationRequest::from_items(call_order_history).with_tools(tools);
    req.tool_search = ToolSearchMode::Client;
    req.search_admission = Some(SearchAdmission::for_row(true, &req.tools));
    let body = build_messages_request(&req);
    let degraded = body.messages().iter().any(|m| match &m.content {
        MessageContent::Blocks(blocks) => blocks.iter().any(|b| {
            matches!(b, ContentBlock::Text { text, .. } if text.contains("[tool_search results]"))
        }),
        _ => false,
    });
    assert!(
        degraded,
        "R(A) before O(C) degrades the discovery Output in D2: {body:#?}"
    );
}

/// Acceptance #24: C11 dedicated pass repairs a carrier-only response where the Call sits BEFORE
/// its Assistant (with empty tool_calls) — which the Assistant-anchored scan alone would miss.
#[test]
fn c11_carrier_only_response() {
    let mut history = vec![
        ConversationItem::user("search tools"),
        m2_client_call("toolu_carrier_only"),
        ConversationItem::assistant("searching..."),
    ];
    let repaired = repair_dangling_tool_calls_stamped(&mut history, |_, _| {
        panic!("ordinary resolver must not run when there are no ordinary tool calls")
    });
    assert_eq!(repaired, 1, "dedicated C11 pass must repair carrier-only Call");
    assert_eq!(history.len(), 4);
    assert!(
        matches!(
            history.get(3),
            Some(ConversationItem::Discovery { item })
                if item.is_client_output()
                    && item.call_id() == Some("toolu_carrier_only")
                    && item.tools().is_empty()
                    && item.id().is_none()
        ),
        "zero-hit Output inserted after Assistant: {history:#?}"
    );
}

/// C8/C8+ pair-atomic id check: when one half of an M->R (`toolu_`) client pair carries a
/// stored `id` and its partner does not, BOTH halves must drop so no lone half crosses to
/// Responses (400 guard).
#[test]
fn m_to_r_mismatched_id_pair_drops_pair_atomically() {
    let call_no_id = m2_client_call("toolu_mismatch_1");
    let out_with_id = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(json!({
            "type": "tool_search_output",
            "id": "tso_forbidden",
            "call_id": "toolu_mismatch_1",
            "status": "completed",
            "execution": "client",
            "tools": [],
        }))
        .unwrap(),
    };
    let call_with_id = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(json!({
            "type": "tool_search_call",
            "id": "tsc_forbidden",
            "call_id": "toolu_mismatch_2",
            "status": "completed",
            "execution": "client",
            "arguments": { "query": "eta" },
        }))
        .unwrap(),
    };
    let out_no_id = m2_client_output("toolu_mismatch_2", false);

    let route_r = route_for(ApiBackend::Responses, true);
    for (label, pair) in [
        ("call_no_id + out_with_id", vec![call_no_id, out_with_id]),
        ("call_with_id + out_no_id", vec![call_with_id, out_no_id]),
    ] {
        let mut history = vec![ConversationItem::user("switch")];
        history.extend(pair);
        let projected = project_switch_history(
            &history,
            "gpt-5.6-codex",
            route_r.boundary(),
            None,
            &route_r,
        );
        assert!(
            projected.items.iter().all(|i| i.discovery().is_none()),
            "{label}: both halves must drop pair-atomically on M->R: {projected:#?}"
        );
        assert_eq!(projected.drops.len(), 2, "{label}: both halves recorded as dropped");
    }
}

/// F1 scoped C11 pass: `repair_dangling_client_discovery_calls_for` repairs ONLY the targeted
/// call_ids and leaves another live client Call untouched.
#[test]
fn c11_scoped_repair_leaves_other_live_call_untouched() {
    let mut history = vec![
        ConversationItem::user("turn A"),
        m2_client_call("toolu_turn_a"),
        ConversationItem::assistant(""),
        ConversationItem::user("turn B"),
        m2_client_call("toolu_turn_b"),
        ConversationItem::assistant(""),
    ];
    let mut target = std::collections::BTreeSet::new();
    target.insert("toolu_turn_a".to_owned());
    let repaired =
        crate::conversation::repair_dangling_client_discovery_calls_for(&mut history, &target);
    assert_eq!(repaired, 1, "only turn A's call is repaired");
    assert!(
        history.iter().any(|i| i
            .discovery()
            .is_some_and(|d| d.is_client_output() && d.call_id() == Some("toolu_turn_a"))),
        "turn A got its zero-hit Output"
    );
    assert!(
        !history.iter().any(|i| i
            .discovery()
            .is_some_and(|d| d.is_client_output() && d.call_id() == Some("toolu_turn_b"))),
        "turn B's live Call must stay untouched"
    );
}
