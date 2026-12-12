use super::{TestHarness, discovery_item, f3_selected_wire};
use serde_json::{Value, json};
use xai_grok_sampling_types::{
    ConversationItem, ConversationRequest, SearchAdmission, ToolCall, ToolExposure, ToolSpec,
};

const FIRST: &str = "srvtoolu_test_1KaEAu";
const SECOND: &str = "srvtoolu_test_agyxxk";
const FIRST_NAMES: &[&str] = &[
    "fleet__storage_volume_size",
    "fleet__storage_snapshot_create",
    "fleet__storage_cluster_dependencies",
    "fleet__storage_cluster_export",
    "fleet__storage_cluster_history",
    "fleet__storage_cluster_inspect",
    "fleet__storage_cluster_list",
    "fleet__storage_cluster_statistics",
    "fleet__storage_cluster_validate",
    "fleet__storage_volume_dependencies",
];
const SONNET_NAMES: &[&str] = &[
    "fleet__storage_volume_size",
    "fleet__storage_snapshot_create",
    "get_command_or_subagent_output",
    "tool_search_tool_bm25",
    "fleet__storage_volume_dependencies",
    "fleet__storage_volume_export",
    "fleet__storage_volume_history",
    "fleet__storage_volume_inspect",
    "fleet__storage_volume_list",
    "fleet__storage_volume_statistics",
];
const HAIKU_NAMES: &[&str] = &[
    "fleet__storage_volume_size",
    "fleet__storage_snapshot_create",
    "fleet__storage_volume_dependencies",
    "fleet__storage_volume_export",
    "fleet__storage_volume_history",
    "fleet__storage_volume_inspect",
    "fleet__storage_volume_list",
    "fleet__storage_volume_statistics",
    "fleet__storage_volume_validate",
    "monitor",
];

// KE-R98-1: sanitized Sonnet and Haiku reference lists, with synthetic prose.
async fn appended_request(second_names: &[&str], called: &str) -> ConversationRequest {
    let h = TestHarness::new();
    h.handle
        .push_user_message(ConversationItem::user("Find the fixture tools"));
    h.handle.push_model_output(ConversationItem::Reasoning(
        xai_grok_sampling_types::synthesized_reasoning_item("synthetic").into(),
    ));
    for (id, query) in [
        (FIRST, "volume size cluster"),
        (SECOND, "fleet volume get size check token"),
    ] {
        h.handle.push_model_output(discovery_item(json!({
            "type":"server_tool_use", "id":id, "name":"tool_search_tool_bm25",
            "input":{"query":query,"limit":10}
        })));
    }
    for (id, names) in [(FIRST, FIRST_NAMES), (SECOND, second_names)] {
        h.handle.push_model_output(discovery_item(json!({
            "type":"tool_search_tool_result", "tool_use_id":id,
            "content":{"type":"tool_search_tool_search_result","tool_references":
                names.iter().map(|name| json!({"type":"tool_reference","tool_name":name})).collect::<Vec<_>>()}
        })));
    }
    h.handle.push_model_output(ConversationItem::Reasoning(
        xai_grok_sampling_types::synthesized_reasoning_item("synthetic").into(),
    ));
    let mut assistant = ConversationItem::assistant_tool_calls(vec![ToolCall {
        namespace: None,
        id: "toolu_test_client".into(),
        name: called.into(),
        arguments: "{}".into(),
    }]);
    if let ConversationItem::Assistant(item) = &mut assistant {
        item.content = "synthetic".into();
    }
    h.handle.push_model_output(assistant);
    h.handle.push_tool_result(ConversationItem::tool_result(
        "toolu_test_client",
        "synthetic result",
    ));
    let history = h.handle.get_conversation().await;
    assert_eq!(
        history
            .iter()
            .filter_map(ConversationItem::discovery)
            .count(),
        4
    );
    let mut names = FIRST_NAMES
        .iter()
        .chain(SONNET_NAMES)
        .chain(HAIKU_NAMES)
        .copied()
        .filter(|name| *name != "tool_search_tool_bm25")
        .collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    let tools = names
        .into_iter()
        .map(|name| ToolSpec {
            name: name.into(),
            description: None,
            parameters: json!({"type":"object","properties":{}}),
            exposure: if name.starts_with("fleet__") {
                ToolExposure::Deferred
            } else {
                ToolExposure::Immediate
            },
            namespace: None,
        })
        .collect();
    let mut request = h
        .handle
        .build_request(tools, None, false, None, "fixture".into(), "next".into())
        .await
        .unwrap();
    request.search_admission = Some(SearchAdmission::for_row(true, &request.tools));
    let discovery = request.items.iter().filter_map(ConversationItem::discovery);
    assert!(xai_grok_sampling_types::tool_search::loaded_tool_set(discovery).is_empty());
    request
}

static ENCODER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn encoded(request: &ConversationRequest) -> Vec<u8> {
    let _guard = ENCODER_LOCK.lock().unwrap();
    encoded_unlocked(request)
}

fn encoded_unlocked(request: &ConversationRequest) -> Vec<u8> {
    let body = xai_grok_sampling_types::conversation::build_messages_request(request);
    xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(&body)
        .unwrap()
        .as_bytes()
        .to_vec()
}

fn wire(request: &ConversationRequest) -> Value {
    serde_json::from_slice(&encoded(request)).unwrap()
}

fn blocks(body: &Value) -> Vec<&Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .collect()
}

fn assert_pairs(body: &Value) {
    let flat = blocks(body);
    let calls = flat
        .iter()
        .filter(|b| b["type"] == "tool_use" && b["name"] == "tool_search_tool_bm25")
        .map(|b| b["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [FIRST, SECOND],
        "both completed search calls must survive D2"
    );
    let results = flat
        .iter()
        .filter(|b| b["type"] == "tool_result" && b["tool_use_id"] != "toolu_test_client")
        .map(|b| b["tool_use_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        [FIRST, SECOND],
        "both completed search results must survive D2"
    );
    let messages = body["messages"].as_array().unwrap();
    let index = messages
        .iter()
        .position(|message| {
            message["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block["type"] == "tool_use" && block["id"] == FIRST)
        })
        .unwrap();
    assert_eq!(messages[index]["role"], "assistant");
    assert_eq!(messages[index + 1]["role"], "user");
    let adjacent_calls = messages[index]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "tool_use")
        .map(|block| block["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(adjacent_calls, [FIRST, SECOND]);
    let adjacent_ids = messages[index + 1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "tool_result")
        .map(|block| block["tool_use_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(adjacent_ids, [FIRST, SECOND]);
}

#[tokio::test]
async fn sonnet_self_reference_keeps_both_pairs() {
    let request = appended_request(SONNET_NAMES, "fleet__storage_volume_size").await;
    let body = wire(&request);
    assert_pairs(&body);
    let expected = SONNET_NAMES
        .iter()
        .copied()
        .filter(|name| *name != "tool_search_tool_bm25")
        .collect::<Vec<_>>();
    partial_backing::assert_references(&body, SECOND, &expected);
}

#[tokio::test]
async fn haiku_immediate_reference_keeps_both_pairs() {
    let request = appended_request(HAIKU_NAMES, "fleet__storage_volume_size").await;
    assert_pairs(&wire(&request));
    let expected_user_id =
        super::super::request_builder::tests::mgw_f2_expected_user_id_hash();
    let mut oracle: Value =
        serde_json::from_slice(include_bytes!("haiku_messages_oracle.json")).unwrap();
    match expected_user_id.as_deref() {
        Some(h) => oracle["metadata"]["user_id"] = json!(h),
        None => {
            oracle.as_object_mut().unwrap().remove("metadata");
        }
    }
    assert_eq!(encoded(&request), serde_json::to_vec(&oracle).unwrap());
    assert_eq!(
        wire(&request)["metadata"]["user_id"].as_str(),
        expected_user_id.as_deref()
    );
}

#[tokio::test]
async fn sonnet_without_self_reference_keeps_both_pairs() {
    let names = SONNET_NAMES
        .iter()
        .copied()
        .filter(|name| *name != "tool_search_tool_bm25")
        .collect::<Vec<_>>();
    let request = appended_request(&names, "fleet__storage_volume_size").await;
    assert_pairs(&wire(&request));
}

#[tokio::test]
async fn unique_deferred_tool_call_stays_declared_with_filtered_search_pair() {
    let request = appended_request(SONNET_NAMES, "fleet__storage_volume_export").await;
    let body = wire(&request);
    assert_pairs(&body);
    let expected = SONNET_NAMES
        .iter()
        .copied()
        .filter(|name| *name != "tool_search_tool_bm25")
        .collect::<Vec<_>>();
    partial_backing::assert_references(&body, SECOND, &expected);
    let declaration = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "fleet__storage_volume_export")
        .unwrap();
    assert_eq!(declaration["defer_loading"], true);
    assert!(blocks(&body).iter().any(
        |block| block["type"] == "tool_use" && block["name"] == "fleet__storage_volume_export"
    ));
}

#[tokio::test]
async fn selected_encoder_raw_replay_keeps_self_reference_pair() {
    let request = appended_request(SONNET_NAMES, "fleet__storage_volume_size").await;
    let body = serde_json::to_value(f3_selected_wire(&request)).unwrap();
    let flat = blocks(&body);
    let calls = flat
        .iter()
        .filter(|b| b["type"] == "server_tool_use")
        .map(|b| b["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(calls, [FIRST, SECOND]);
    let results = flat
        .iter()
        .filter(|b| b["type"] == "tool_search_tool_result")
        .map(|b| b["tool_use_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results, [FIRST, SECOND]);
    assert!(flat.iter().any(|b| {
        b["type"] == "tool_search_tool_result"
            && b["content"]["tool_references"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reference| reference["tool_name"] == "tool_search_tool_bm25")
    }));
}

#[path = "messages_partial_backing_tests.rs"]
mod partial_backing;
