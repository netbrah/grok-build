//! Search-mode change on resume (engineering-lead/search-mode-resume): pins.
//!
//! The tool-search mode is re-read from the catalog row on every resume and
//! switch, so a session that ran client-executed search can resume on a
//! server-search row, and the reverse. The stored history keeps the other
//! quadrant's discovery pair and calls to tools the new row does not declare.
//!
//! Rule pinned here (harness-lead ruling 2026-12-15 00:43 ET, which rejected
//! send-time lowering and function_call-to-text): across a flip, in both
//! directions, replay stays raw.
//! - an off-mode `tool_search_call`/`tool_search_output` (its `execution` is
//!   not the request's declared quadrant) reaches the wire raw, with its own
//!   `execution` and `call_id`, not as a text placeholder;
//! - every `function_call` stays a typed item, including calls to tools the new
//!   row neither declares nor loads on-mode, and is paired one-to-one by
//!   `call_id` with its typed `function_call_output`: no orphan either way.
//!
//! Wire receipts, gpt-5.4-mini, store:false, every valid cross-mode body
//! returned 200 (box POSTs 2026-12-14/15, evidence
//! wt/grok-build/engineering-lead-search-mode-resume.evidence/probes-q and
//! probes-q3b2): q1 client pair under a hosted declaration; q2 server pair
//! under a client declaration; q3a namespaced call to an undeclared
//! namespace; q3b-corrected plain call to a tool absent from `tools[]`. Bodies
//! from harness-lab knowledge/openai/search-mode-resume/HANDOFF-oai-harness.md
//! @cb230d4. Lowering would strip search context with no wire reason, so a
//! future lowering has to change this pinned rule on purpose.
//!
//! Definitions, all over the one request body being checked:
//! - declared quadrant: from the request's own `tools[]` entry of type
//!   `tool_search`. `execution: "client"` is client; a bare or
//!   `execution: "server"` entry is server; no entry is none.
//! - on-mode search output: an `input[]` item of type `tool_search_output`
//!   in the same request whose `execution` string equals the declared
//!   quadrant. With no declaration, no output is on-mode.
//! - declared: a top-level `tools[]` function with that `name`, or a member
//!   with that `name` inside a `tools[]` namespace with that `name`.
//! - loaded by an on-mode search output: that output's `tools` list contains
//!   the tool, matched by name plus namespace: a top-level function entry
//!   with the call's `name` (call `namespace` absent, or equal to the name),
//!   or a namespace entry named the call's `namespace` whose `tools` contain
//!   a member named the call's `name`.
//!
//! The same-mode control pins the hosted pair raw with no stray call.
//!
//! `SEARCH_MODE_RESUME_DUMP`, when set to a directory, receives the encoded
//! bodies the live probes post. `SEARCH_MODE_RESUME_LIVE`, when set to a JSON
//! file, swaps provider-minted items into those dumped bodies.

use super::responses::responses_route_body;
use super::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;

const MODEL: &str = "gpt-5.4-mini";

fn disc(raw: Value) -> ConversationItem {
    ConversationItem::Discovery {
        item: tool_search::ToolSearchItem::from_wire(raw).expect("discovery fixture"),
    }
}

fn object_params() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": false})
}

fn spec(name: &str, exposure: ToolExposure, namespace: Option<&str>) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: Some(format!("{name} tool.")),
        parameters: object_params(),
        exposure,
        namespace: namespace.map(str::to_owned),
    }
}

fn call(id: &str, name: &str, namespace: Option<&str>, arguments: &str) -> ToolCall {
    ToolCall {
        namespace: namespace.map(str::to_owned),
        id: Arc::<str>::from(id),
        name: name.to_owned(),
        arguments: Arc::<str>::from(arguments),
    }
}

fn crm_list_definition() -> Value {
    json!({
        "type": "function",
        "name": "crm__list",
        "description": "List CRM accounts.",
        "parameters": object_params(),
    })
}

fn client_tool_search_call() -> Value {
    json!({
        "id": "tsc_client_resume_1",
        "type": "tool_search_call",
        "status": "completed",
        "arguments": {"query": "crm accounts", "limit": 8},
        "call_id": "call_tsc_resume_1",
        "execution": "client",
    })
}

fn server_tool_search_call() -> Value {
    json!({
        "id": "tsc_server_resume_1",
        "type": "tool_search_call",
        "status": "completed",
        "arguments": {"paths": ["mcp__crm"]},
        "call_id": null,
        "execution": "server",
    })
}

fn server_tool_search_output() -> Value {
    json!({
        "id": "tso_server_resume_1",
        "type": "tool_search_output",
        "status": "completed",
        "call_id": null,
        "execution": "server",
        "tools": [{
            "type": "namespace",
            "name": "mcp__crm",
            "description": "Tools from the crm MCP server.",
            "tools": [{
                "type": "function",
                "name": "list",
                "description": "List CRM accounts.",
                "parameters": object_params(),
                "defer_loading": true,
            }],
        }],
    })
}

struct ServerHistory {
    call: Value,
    output: Value,
    function_call: ToolCall,
}

fn fixture_server_history() -> ServerHistory {
    ServerHistory {
        call: server_tool_search_call(),
        output: server_tool_search_output(),
        function_call: call("call_crm_ns_1", "list", Some("mcp__crm"), "{}"),
    }
}

/// History a client-search Codex row stores: the search_tool/use_tool bridge
/// pair, a client-executed discovery pair the harness answered, and the
/// top-level call that answer loaded.
fn client_search_history(tsc: Value) -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("List my CRM accounts. Use your tools."),
        ConversationItem::assistant_tool_calls(vec![call(
            "call_st_resume_1",
            "search_tool",
            None,
            r#"{"query":"crm accounts"}"#,
        )]),
        ConversationItem::tool_result("call_st_resume_1", "crm__list: List CRM accounts."),
        ConversationItem::assistant_tool_calls(vec![call(
            "call_ut_resume_1",
            "use_tool",
            None,
            r#"{"tool_name":"crm__list","arguments":{}}"#,
        )]),
        ConversationItem::tool_result("call_ut_resume_1", r#"[{"id":"A1","name":"Acme"}]"#),
        disc(tsc),
        ConversationItem::Discovery {
            item: tool_search::ToolSearchItem::client_answer(
                "call_tsc_resume_1",
                vec![crm_list_definition()],
            ),
        },
        ConversationItem::assistant_tool_calls(vec![call(
            "call_crm_resume_1",
            "crm__list",
            None,
            "{}",
        )]),
        ConversationItem::tool_result("call_crm_resume_1", r#"[{"id":"A1","name":"Acme"}]"#),
        ConversationItem::user("Thanks. Now say in one short line how many accounts there are."),
    ]
}

/// History a server-search Codex row stores: the provider's hosted pair and
/// the namespaced call its output loaded.
fn server_search_history(history: &ServerHistory) -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("List my CRM accounts. Use your tools."),
        disc(history.call.clone()),
        disc(history.output.clone()),
        ConversationItem::assistant_tool_calls(vec![history.function_call.clone()]),
        ConversationItem::tool_result(
            history.function_call.id.as_ref(),
            r#"[{"id":"A1","name":"Acme"}]"#,
        ),
        ConversationItem::user("Thanks. Now say in one short line how many accounts there are."),
    ]
}

/// What an eligible Codex server row declares once one MCP member is
/// namespaced: the bridge is withheld and the member rides deferred.
fn server_row(items: Vec<ConversationItem>) -> ConversationRequest {
    let mut request = ConversationRequest::from_items(items).with_model(MODEL);
    request.tool_search = crate::ToolSearchMode::Server;
    request.responses_dialect = Some(ResponsesReplayDialect::Codex);
    request.tools = vec![
        spec("read_file", ToolExposure::Immediate, None),
        spec("crm__list", ToolExposure::Deferred, Some("mcp__crm")),
    ];
    request.search_admission = Some(crate::SearchAdmission::for_row(false, &request.tools));
    request
}

/// What a Codex client row declares: MCP members left out, the bridge kept,
/// and the client-shaped tool_search declaration admitted.
fn client_row(items: Vec<ConversationItem>) -> ConversationRequest {
    let mut request = ConversationRequest::from_items(items).with_model(MODEL);
    request.tool_search = crate::ToolSearchMode::Client;
    request.responses_dialect = Some(ResponsesReplayDialect::Codex);
    request.tools = vec![
        spec("read_file", ToolExposure::Immediate, None),
        spec("search_tool", ToolExposure::Immediate, None),
        spec("use_tool", ToolExposure::Immediate, None),
    ];
    request.search_admission = Some(crate::SearchAdmission::for_row(true, &request.tools));
    request
}

/// The body the sampler sends: route body plus the Codex raw-input splices.
fn encoded(request: &ConversationRequest) -> Value {
    let mut body = responses_route_body(request);
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        for replacement in request.raw_responses_input_replacements(ResponsesReplayDialect::Codex) {
            if let Some(slot) = input.get_mut(replacement.input_item_index) {
                *slot = replacement.value;
            }
        }
    }
    body
}

fn input_of(body: &Value) -> &[Value] {
    body.get("input")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn tools_of(body: &Value) -> &[Value] {
    body.get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// The quadrant the request's own tool_search declaration selects: an entry
/// that says client is client; a bare or server entry is server.
fn declared_quadrant(body: &Value) -> Option<&'static str> {
    tools_of(body)
        .iter()
        .find(|tool| tool.get("type").and_then(Value::as_str) == Some("tool_search"))
        .map(|tool| match tool.get("execution").and_then(Value::as_str) {
            Some("client") => "client",
            _ => "server",
        })
}

fn is_search_item(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("tool_search_call" | "tool_search_output")
    )
}

/// Search items on the wire whose execution is not the declared quadrant.
fn off_mode_search_items(body: &Value) -> Vec<String> {
    let quadrant = declared_quadrant(body);
    input_of(body)
        .iter()
        .enumerate()
        .filter(|(_, item)| is_search_item(item))
        .filter(|(_, item)| item.get("execution").and_then(Value::as_str) != quadrant)
        .map(|(index, item)| format!("input[{index}] {item}"))
        .collect()
}

fn collect_callable(
    entries: &[Value],
    top: &mut BTreeSet<String>,
    members: &mut BTreeSet<(String, String)>,
) {
    for entry in entries {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        match entry.get("type").and_then(Value::as_str) {
            Some("function") => {
                top.insert(name);
            }
            Some("namespace") => {
                for member in entry
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(member_name) = member.get("name").and_then(Value::as_str) {
                        members.insert((name.clone(), member_name.to_owned()));
                    }
                }
            }
            _ => {}
        }
    }
}

/// `function_call` items naming a tool that is neither declared in `tools[]`
/// nor loaded by an on-mode search output, both by name plus namespace as
/// defined in the module doc.
fn undeclared_unloaded_calls(body: &Value) -> Vec<String> {
    let quadrant = declared_quadrant(body);
    let mut top = BTreeSet::new();
    let mut members = BTreeSet::new();
    collect_callable(tools_of(body), &mut top, &mut members);
    for item in input_of(body) {
        if item.get("type").and_then(Value::as_str) == Some("tool_search_output")
            && quadrant.is_some()
            && item.get("execution").and_then(Value::as_str) == quadrant
        {
            let loaded = item
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            collect_callable(&loaded, &mut top, &mut members);
        }
    }
    input_of(body)
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
            let namespace = item.get("namespace").and_then(Value::as_str);
            let callable = match namespace {
                None => top.contains(name),
                Some(ns) if ns == name => top.contains(name),
                Some(ns) => members.contains(&(ns.to_owned(), name.to_owned())),
            };
            (!callable).then(|| {
                format!(
                    "{}{}",
                    namespace.map(|ns| format!("{ns}.")).unwrap_or_default(),
                    name
                )
            })
        })
        .collect()
}

/// Every `function_call` and `function_call_output` stays a typed item, and the
/// two are paired one-to-one by `call_id`: no orphan in either direction.
fn assert_calls_typed_and_paired(body: &Value) {
    let ids = |kind: &str| -> Vec<String> {
        let mut ids: Vec<String> = input_of(body)
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some(kind))
            .map(|item| {
                item.get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        ids.sort();
        ids
    };
    let calls = ids("function_call");
    let outputs = ids("function_call_output");
    assert!(
        !calls.is_empty(),
        "history calls must reach the wire typed: {body}"
    );
    let unique: BTreeSet<&String> = calls.iter().collect();
    assert_eq!(
        unique.len(),
        calls.len(),
        "one function_call per call_id: {calls:?}"
    );
    assert_eq!(calls, outputs, "calls and outputs must pair by call_id");
}

/// The off-mode search items on the wire, as (type, execution, call_id).
fn off_mode_pair(body: &Value) -> Vec<(String, String, Value)> {
    let quadrant = declared_quadrant(body);
    input_of(body)
        .iter()
        .filter(|item| is_search_item(item))
        .filter(|item| item.get("execution").and_then(Value::as_str) != quadrant)
        .map(|item| {
            (
                item.get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                item.get("execution")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                item.get("call_id").cloned().unwrap_or(Value::Null),
            )
        })
        .collect()
}

/// Pin (receipt q1, 200): a client pair replayed under a hosted declaration
/// stays raw, with `execution: "client"` and its `call_id`.
#[test]
fn client_to_server_resume_replays_the_client_search_pair_raw() {
    let body = encoded(&server_row(
        client_search_history(client_tool_search_call()),
    ));
    assert_eq!(
        declared_quadrant(&body),
        Some("server"),
        "server row declares hosted search"
    );
    let id = json!("call_tsc_resume_1");
    assert_eq!(
        off_mode_pair(&body),
        vec![
            (
                "tool_search_call".to_owned(),
                "client".to_owned(),
                id.clone()
            ),
            ("tool_search_output".to_owned(), "client".to_owned(), id),
        ],
        "the client pair must reach a server-search request raw: {body}"
    );
}

/// Pin (receipts q3b-corrected and q1, 200): calls the server row does not
/// declare (the bridge and the flat CRM call) stay typed and paired.
#[test]
fn client_to_server_resume_keeps_calls_typed_and_paired() {
    let body = encoded(&server_row(
        client_search_history(client_tool_search_call()),
    ));
    assert_calls_typed_and_paired(&body);
    assert_eq!(
        undeclared_unloaded_calls(&body),
        vec!["search_tool", "use_tool", "crm__list"],
        "undeclared calls replay as typed calls, not text"
    );
}

/// Pin (receipt q2, 200): a hosted pair replayed under a client declaration
/// stays raw, with `execution: "server"` and a null `call_id`.
#[test]
fn server_to_client_resume_replays_the_server_search_pair_raw() {
    let body = encoded(&client_row(
        server_search_history(&fixture_server_history()),
    ));
    assert_eq!(
        declared_quadrant(&body),
        Some("client"),
        "client row declares client search"
    );
    assert_eq!(
        off_mode_pair(&body),
        vec![
            (
                "tool_search_call".to_owned(),
                "server".to_owned(),
                Value::Null
            ),
            (
                "tool_search_output".to_owned(),
                "server".to_owned(),
                Value::Null
            ),
        ],
        "the hosted pair must reach a client-search request raw: {body}"
    );
}

/// Pin (receipt q3a, 200): the namespaced call into an undeclared namespace
/// stays typed, namespace kept, and paired.
#[test]
fn server_to_client_resume_keeps_calls_typed_and_paired() {
    let body = encoded(&client_row(
        server_search_history(&fixture_server_history()),
    ));
    assert_calls_typed_and_paired(&body);
    assert_eq!(
        undeclared_unloaded_calls(&body),
        vec!["mcp__crm.list"],
        "the namespaced call replays typed with its namespace"
    );
}

/// Control: same-mode replay keeps the hosted pair raw and the namespaced
/// call loaded on-mode, so nothing is off-mode or stray.
#[test]
fn same_mode_server_resume_still_replays_the_hosted_pair() {
    let body = encoded(&server_row(
        server_search_history(&fixture_server_history()),
    ));
    let raw_pair = input_of(&body)
        .iter()
        .filter(|item| is_search_item(item))
        .count();
    assert_eq!(raw_pair, 2, "same-mode hosted pair must stay raw: {body}");
    assert!(off_mode_search_items(&body).is_empty());
    assert!(undeclared_unloaded_calls(&body).is_empty());
}

fn live_items() -> Option<Value> {
    let path = std::env::var("SEARCH_MODE_RESUME_LIVE")
        .ok()
        .filter(|path| !path.is_empty())?;
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    Some(serde_json::from_str(&text).expect("live items JSON"))
}

fn live_server_history(live: &Value) -> Option<ServerHistory> {
    let call_value = live.get("server_tsc")?.clone();
    let output = live.get("server_tso")?.clone();
    let fc = live.get("server_fc")?;
    let function_call = call(
        fc.get("call_id")?.as_str()?,
        fc.get("name")?.as_str()?,
        fc.get("namespace").and_then(Value::as_str),
        fc.get("arguments").and_then(Value::as_str).unwrap_or("{}"),
    );
    Some(ServerHistory {
        call: call_value,
        output,
        function_call,
    })
}

fn without(
    items: Vec<ConversationItem>,
    drop: impl Fn(&ConversationItem) -> bool,
) -> Vec<ConversationItem> {
    items.into_iter().filter(|item| !drop(item)).collect()
}

fn is_discovery(item: &ConversationItem) -> bool {
    matches!(item, ConversationItem::Discovery { .. })
}

fn calls_named(item: &ConversationItem, names: &[&str]) -> bool {
    matches!(item, ConversationItem::Assistant(assistant)
        if assistant.tool_calls.iter().any(|tc| names.contains(&tc.name.as_str())))
}

fn results_for(item: &ConversationItem, ids: &[&str]) -> bool {
    matches!(item, ConversationItem::ToolResult(result) if ids.contains(&result.tool_call_id.as_str()))
}

/// Encoder dump for the live probes. A no-op unless SEARCH_MODE_RESUME_DUMP is set.
#[test]
fn search_mode_resume_probe_body_dump() {
    let Some(dir) = std::env::var("SEARCH_MODE_RESUME_DUMP")
        .ok()
        .filter(|dir| !dir.is_empty())
    else {
        return;
    };
    let live = live_items().unwrap_or(Value::Null);
    let tsc = live
        .get("client_tsc")
        .cloned()
        .unwrap_or_else(client_tool_search_call);
    let server = live_server_history(&live).unwrap_or_else(fixture_server_history);
    let opening = || {
        vec![ConversationItem::user(
            "List my CRM accounts. Use your tools.",
        )]
    };
    let client_history = client_search_history(tsc);
    let server_history = server_search_history(&server);
    let bridge_ids = ["call_st_resume_1", "call_ut_resume_1"];
    let server_fc_id = server.function_call.id.to_string();
    let bodies = [
        ("gen_client_turn1", encoded(&client_row(opening()))),
        ("gen_server_turn1", encoded(&server_row(opening()))),
        (
            "a_client_to_server",
            encoded(&server_row(client_history.clone())),
        ),
        (
            "a_drop_offmode_pair",
            encoded(&server_row(without(client_history.clone(), is_discovery))),
        ),
        (
            "a_drop_bridge_calls",
            encoded(&server_row(without(client_history.clone(), |item| {
                calls_named(item, &["search_tool", "use_tool"]) || results_for(item, &bridge_ids)
            }))),
        ),
        (
            "b_server_to_client",
            encoded(&client_row(server_history.clone())),
        ),
        (
            "b_drop_offmode_pair",
            encoded(&client_row(without(server_history.clone(), is_discovery))),
        ),
        (
            "b_drop_namespaced_call",
            encoded(&client_row(without(server_history, |item| {
                calls_named(item, &[server.function_call.name.as_str()])
                    || results_for(item, &[server_fc_id.as_str()])
            }))),
        ),
    ];
    std::fs::create_dir_all(&dir).expect("dump dir");
    for (name, body) in bodies {
        let path = std::path::Path::new(&dir).join(format!("{name}.body.json"));
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&body).expect("body json"),
        )
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    }
}
