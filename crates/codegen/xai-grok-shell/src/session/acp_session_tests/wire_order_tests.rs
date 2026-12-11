//! w2 on the shell selector. `HISTORY_S3_TEST_REQUIREMENT=Selected` is what
//! kp-port-b will send. The p0 shape is ant's `[T1, server_tool_use, result,
//! T2, tool_use]`, built from the messages-order block schema rather than the
//! longer captured transcripts (those stay on ef9fb87d's own suite).

use std::time::Duration;

use futures_util::stream;
use futures_util::StreamExt;
use serde_json::{json, Value};
use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
use xai_grok_sampling_types::messages::MessageStreamEvent;
use xai_grok_sampling_types::SamplingError;

use super::switch_projection::{select_native_history, HISTORY_S3_TEST_REQUIREMENT};

const MODEL: &str = "claude-opus-5.5";

fn p0_blocks() -> Vec<Value> {
    let thinking = |text: &str, signature: &str| json!({"type":"thinking","thinking":text,"signature":signature});
    vec![
        thinking("first thought", "sig-t1"),
        json!({"type":"server_tool_use","id":"srvtoolu_p0","name":"tool_search_tool_bm25","input":{"query":"refprobe"}}),
        json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_p0","content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"refprobe__cluster_probe"}]}}),
        thinking("second thought", "sig-t2"),
        json!({"type":"tool_use","id":"toolu_p0","name":"refprobe__cluster_probe","input":{"cluster":"vsim","command":"version"}}),
    ]
}

fn p0_frames() -> Vec<Value> {
    let blocks = p0_blocks();
    let mut wire = vec![json!({"type":"message_start","message":{
        "id":"msg_p0","type":"message","role":"assistant","model":MODEL,
        "content":[],"stop_reason":null,"container":null,"stop_details":null,
        "usage":{"input_tokens":10,"output_tokens":0,"cache_read_input_tokens":2,
            "cache_creation_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":1,"ephemeral_1h_input_tokens":2},
            "output_tokens_details":{"thinking_tokens":1}}}})];
    for (index, block) in blocks.into_iter().enumerate() {
        let index = u32::try_from(index).expect("index");
        wire.push(json!({"type":"content_block_start","index":index,"content_block":block}));
        wire.push(json!({"type":"content_block_stop","index":index}));
    }
    wire.push(
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_details":null},
        "usage":{"input_tokens":11,"output_tokens":7,"cache_read_input_tokens":4,
            "cache_creation_input_tokens":5,"output_tokens_details":{"thinking_tokens":2}}}),
    );
    wire.push(json!({"type":"message_stop"}));
    wire
}

async fn selected_p0_bytes() -> Vec<u8> {
    // An Inactive row: only the task-local override can make this Selected.
    let requirement = select_native_history(
        xai_grok_sampling_types::ApiBackend::Responses,
        false,
        false,
    );
    assert_eq!(
        requirement,
        NativeHistoryRequirement::Selected,
        "w2 reads HISTORY_S3_TEST_REQUIREMENT"
    );
    let parsed: Vec<MessageStreamEvent> = p0_frames()
        .into_iter()
        .map(|frame| serde_json::from_value(frame).expect("p0 frame parses"))
        .collect();
    let raw = stream::iter(
        parsed
            .into_iter()
            .map(|event| Ok::<_, SamplingError>(event)),
    );
    let events = xai_grok_sampler::stream_messages(
        raw.boxed(),
        None,
        xai_grok_sampler::RequestId::from("wire-order-selected"),
        Duration::from_secs(5),
    )
    .collect::<Vec<_>>()
    .await;
    let response = events
        .iter()
        .find_map(|event| match event {
            xai_grok_sampler::SamplingEvent::Completed { response, .. } => Some(response),
            xai_grok_sampler::SamplingEvent::Failed { error, .. } => {
                panic!("selected p0 stream failed: {error:?}")
            }
            _ => None,
        })
        .expect("selected p0 completed");
    encode_selected(requirement, response).await
}

async fn encode_selected(
    requirement: NativeHistoryRequirement,
    response: &xai_grok_sampling_types::ConversationResponse,
) -> Vec<u8> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{
        NativeReplayDialect, NativeReplayDomain,
    };
    use xai_grok_sampling_types::{
        ApiBackend, ConversationItem, ConversationRequest, SearchAdmission, ToolExposure, ToolSpec,
    };

    let mut items = vec![ConversationItem::user("Probe vsim")];
    items.extend(response.items.clone());
    items.push(ConversationItem::tool_result(
        "toolu_p0",
        "CLUSTER-PROBE-OK",
    ));
    let admission = SearchAdmission {
        supports_search_tool: true,
        has_searchable_tools: true,
    };
    let mut request = ConversationRequest::from_items(items).with_model(MODEL);
    request.max_output_tokens = Some(512);
    request.search_admission = Some(admission);
    request.tools = vec![ToolSpec {
        namespace: None,
        name: "refprobe__cluster_probe".into(),
        description: Some("Probe the cluster".into()),
        parameters: json!({"type":"object"}),
        exposure: ToolExposure::Immediate,
    }];
    if requirement == NativeHistoryRequirement::Selected {
        let context = NativeHistoryRequestContext::captured(
            requirement,
            NativeHistoryCapture {
                history: NativeHistoryBoundary {
                    items: request.items.len() as u64,
                    digest: "0".repeat(64),
                },
                history_revision: 1,
                lineage: NativeLineage {
                    id: "wire-order".into(),
                    source_revision: 1,
                    source_digest: "0".repeat(64),
                },
                native_generation: 1,
                high_water: 1,
                projection_revision: 0,
                strict_append_sequence: 1,
                binding_generation: 1,
                install_generation: 1,
                issued_request: "wire-order".into(),
                target: NativeReplayDomain {
                    backend: ApiBackend::Messages,
                    dialect: NativeReplayDialect::Messages,
                    model: MODEL.into(),
                    row: MODEL.into(),
                    provider: "anthropic".into(),
                    deployment: "test".into(),
                    deployment_revision: "test".into(),
                    endpoint: "https://example.invalid/v1/messages".into(),
                    principal: "test".into(),
                },
                execution: NativeHistoryExecution::Server,
                original_admission: admission,
                versions: NativeHistoryVersions {
                    schema: 3,
                    policy: 1,
                    projection: 1,
                    reader: 3,
                    limits: 2,
                },
            },
            NativeHistoryWriteAuthority::SendOnly,
        );
        request.native_history = Some(
            xai_grok_sampling_types::request_validation::NativeHistoryRequest::new(context, None),
        );
    }
    let messages = xai_grok_sampling_types::build_messages_request(&request);
    let encoded =
        xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
            &messages,
        )
        .unwrap_or_else(|err| panic!("selected p0 encode refused: {err:?}"));
    encoded.as_bytes().to_vec()
}

#[tokio::test(flavor = "current_thread")]
async fn native_messages_replay_wire_order_w2_selected_p0_bytes() {
    let bytes = HISTORY_S3_TEST_REQUIREMENT
        .scope(NativeHistoryRequirement::Selected, selected_p0_bytes())
        .await;
    let pos = |needle: &str| {
        bytes
            .windows(needle.len())
            .position(|window| window == needle.as_bytes())
            .unwrap_or_else(|| panic!("selected next request missing {needle}"))
    };
    // `toolu_p0` is a suffix of `srvtoolu_p0`, so the id key is the byte anchor.
    let t1 = pos("sig-t1");
    let search = pos("\"id\":\"srvtoolu_p0\"");
    let result = pos("\"tool_use_id\":\"srvtoolu_p0\"");
    let t2 = pos("sig-t2");
    let tool = pos("\"id\":\"toolu_p0\"");
    assert!(
        t1 < search && search < result && result < t2 && t2 < tool,
        "w2 HISTORY_S3_TEST_REQUIREMENT=Selected next request is not provider order t1={t1} search={search} result={result} t2={t2} tool={tool}"
    );
    // Full content bytes, as the sampler w2 asserts: the p0 assistant message
    // must carry exactly `[T1, server_tool_use, result, T2, tool_use]`.
    let body: Value = serde_json::from_slice(&bytes).expect("selected next request is json");
    let content = body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .find(|message| {
            message["role"] == "assistant"
                && message["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["signature"] == "sig-t1"))
        })
        .map(|message| &message["content"])
        .expect("assistant content carrying sig-t1");
    assert_eq!(
        serde_json::to_vec(content).expect("actual content bytes"),
        serde_json::to_vec(&Value::Array(p0_blocks())).expect("provider content bytes"),
        "w2 HISTORY_S3_TEST_REQUIREMENT=Selected p0 assistant content is not byte-equal to provider order"
    );
}
