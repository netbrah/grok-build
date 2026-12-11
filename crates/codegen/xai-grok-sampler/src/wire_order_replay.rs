//! w2–w5 provider-order replay.
//!
//! Ant's p0 shape is `[T1, server_tool_use, result, T2, tool_use]`, built from
//! the messages-order block schema (`thinking` + signature, `srvtoolu_`,
//! `tool_search_tool_bm25`, `tool_search_tool_result`, client `tool_use`).
//! The three captured transcripts added by ef9fb87d are longer and stay on
//! that commit's own suite. No provider calls.

use std::time::Duration;

use futures_util::stream;
use futures_util::StreamExt;
use serde_json::{json, Value};
use xai_grok_sampling_types::conversation::native_search_history::{
    NativeHistoryBoundary, NativeHistoryCapture, NativeHistoryExecution,
    NativeHistoryRequestContext, NativeHistoryRequirement, NativeHistoryVersions,
    NativeHistoryWriteAuthority, NativeLineage,
};
use xai_grok_sampling_types::conversation::projection::{NativeReplayDialect, NativeReplayDomain};
use xai_grok_sampling_types::messages::MessageStreamEvent;
use xai_grok_sampling_types::{
    ApiBackend, ConversationItem, ConversationRequest, SamplingError, SearchAdmission,
    ToolExposure, ToolSpec,
};

use crate::events::SamplingEvent;
use crate::RequestId;

const MODEL: &str = "claude-opus-5.5";
const SIG_T1: &str = "sig-t1";
const SIG_T2: &str = "sig-t2";
const SRV_ID: &str = "srvtoolu_p0";
const TOOL_ID: &str = "toolu_p0";
const TOOL_NAME: &str = "refprobe__cluster_probe";

fn start() -> Value {
    json!({"type":"message_start","message":{
        "id":"msg_p0","type":"message","role":"assistant","model":MODEL,
        "content":[],"stop_reason":null,"container":null,"stop_details":null,
        "usage":{"input_tokens":10,"output_tokens":0,"cache_read_input_tokens":2,
            "cache_creation_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":1,"ephemeral_1h_input_tokens":2},
            "output_tokens_details":{"thinking_tokens":1}}}})
}

fn terminal(reason: &str) -> Value {
    json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_details":null},
        "usage":{"input_tokens":11,"output_tokens":7,"cache_read_input_tokens":4,
            "cache_creation_input_tokens":5,"output_tokens_details":{"thinking_tokens":2}}})
}

fn block(index: u32, content: Value) -> Value {
    json!({"type":"content_block_start","index":index,"content_block":content})
}

fn stop(index: u32) -> Value {
    json!({"type":"content_block_stop","index":index})
}

fn thinking(text: &str, signature: &str) -> Value {
    json!({"type":"thinking","thinking":text,"signature":signature})
}

fn server_tool_use(id: &str) -> Value {
    json!({"type":"server_tool_use","id":id,"name":"tool_search_tool_bm25","input":{"query":"refprobe"}})
}

fn search_result(id: &str) -> Value {
    json!({
        "type": "tool_search_tool_result",
        "tool_use_id": id,
        "content": {
            "type": "tool_search_tool_search_result",
            "tool_references": [{"type": "tool_reference", "tool_name": TOOL_NAME}]
        }
    })
}

fn client_tool(id: &str) -> Value {
    json!({"type":"tool_use","id":id,"name":TOOL_NAME,"input":{"cluster":"vsim","command":"version"}})
}

fn text_block(text: &str) -> Value {
    json!({"type":"text","text":text})
}

/// Ant lab p0: thinking, one server search, thinking again, then the client call.
fn p0_content() -> Vec<Value> {
    vec![
        thinking("first thought", SIG_T1),
        server_tool_use(SRV_ID),
        search_result(SRV_ID),
        thinking("second thought", SIG_T2),
        client_tool(TOOL_ID),
    ]
}

fn opus_control_content() -> Vec<Value> {
    vec![
        thinking("first thought", SIG_T1),
        server_tool_use(SRV_ID),
        search_result(SRV_ID),
        text_block("opus answer"),
        client_tool(TOOL_ID),
    ]
}

fn plain_control_content() -> Vec<Value> {
    vec![
        thinking("only thought", SIG_T1),
        text_block("plain answer"),
        client_tool(TOOL_ID),
    ]
}

async fn decode(content: &[Value]) -> Vec<ConversationItem> {
    let mut wire = vec![start()];
    for (index, raw) in content.iter().enumerate() {
        let index = u32::try_from(index).expect("block index");
        wire.push(block(index, raw.clone()));
        wire.push(stop(index));
    }
    wire.push(terminal("tool_use"));
    wire.push(json!({"type":"message_stop"}));
    let parsed: Vec<MessageStreamEvent> = wire
        .into_iter()
        .map(|frame| serde_json::from_value(frame).expect("wire frame parses"))
        .collect();
    let raw = stream::iter(
        parsed
            .into_iter()
            .map(|event| Ok::<_, SamplingError>(event)),
    );
    let events = crate::stream_messages(
        raw.boxed(),
        None,
        RequestId::from("wire-order"),
        Duration::from_secs(5),
    )
    .collect::<Vec<_>>()
    .await;
    for event in &events {
        if let SamplingEvent::Failed { error, .. } = event {
            panic!("wire-order stream failed: {error:?}");
        }
    }
    events
        .into_iter()
        .find_map(|event| match event {
            SamplingEvent::Completed { response, .. } => Some(response.items),
            _ => None,
        })
        .expect("wire-order stream completed")
}

fn replay_request(items: Vec<ConversationItem>, selected: bool) -> ConversationRequest {
    let admission = SearchAdmission {
        supports_search_tool: true,
        has_searchable_tools: true,
    };
    let mut request = ConversationRequest::from_items(items).with_model(MODEL);
    request.max_output_tokens = Some(512);
    request.search_admission = Some(admission);
    request.tools = vec![ToolSpec {
        namespace: None,
        name: TOOL_NAME.into(),
        description: Some("Probe the cluster".into()),
        parameters: json!({
            "type": "object",
            "properties": {
                "cluster": {"type": "string"},
                "command": {"type": "string"}
            },
            "required": ["cluster", "command"]
        }),
        exposure: ToolExposure::Immediate,
    }];
    if selected {
        let context = NativeHistoryRequestContext::captured(
            NativeHistoryRequirement::Selected,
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
    request
}

fn encode(items: Vec<ConversationItem>, selected: bool) -> (Value, Vec<u8>) {
    let request = replay_request(items, selected);
    let messages = xai_grok_sampling_types::build_messages_request(&request);
    let encoded =
        xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
            &messages,
        )
        .unwrap_or_else(|err| panic!("wire-order encode refused: {err:?}"));
    let bytes = encoded.as_bytes().to_vec();
    let body = serde_json::from_slice(&bytes).expect("encoded body is json");
    (body, bytes)
}

async fn history_for(content: &[Value], prompt: &str) -> Vec<ConversationItem> {
    let mut items = vec![ConversationItem::user(prompt)];
    items.extend(decode(content).await);
    if content.iter().any(|block| block["type"] == "tool_use") {
        items.push(ConversationItem::tool_result(TOOL_ID, "CLUSTER-PROBE-OK"));
    }
    items
}

fn fingerprints(body: &Value) -> Vec<String> {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for message in messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("?");
        match message.get("content") {
            Some(Value::String(text)) => out.push(format!("{role}:text:{text}")),
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    let kind = block.get("type").and_then(Value::as_str).unwrap_or("?");
                    let key = block
                        .get("signature")
                        .and_then(Value::as_str)
                        .or_else(|| block.get("id").and_then(Value::as_str))
                        .or_else(|| block.get("tool_use_id").and_then(Value::as_str))
                        .or_else(|| block.get("text").and_then(Value::as_str))
                        .unwrap_or("");
                    out.push(format!("{role}:{kind}:{key}"));
                }
            }
            _ => out.push(format!("{role}:?")),
        }
    }
    out
}

fn assistant_content_with<'a>(body: &'a Value, signature: &str) -> &'a Value {
    body.get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages.iter().find(|message| {
                message.get("role").and_then(Value::as_str) == Some("assistant")
                    && message
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|blocks| {
                            blocks.iter().any(|block| {
                                block.get("signature").and_then(Value::as_str) == Some(signature)
                            })
                        })
            })
        })
        .and_then(|message| message.get("content"))
        .unwrap_or_else(|| {
            panic!(
                "no assistant content carrying {signature}: {}",
                fingerprints(body).join(" | ")
            )
        })
}

fn byte_pos(bytes: &[u8], needle: &str) -> usize {
    bytes
        .windows(needle.len())
        .position(|window| window == needle.as_bytes())
        .unwrap_or_else(|| panic!("encoded body missing {needle}"))
}

#[tokio::test]
async fn wire_order_w2_selected_p0_next_request_is_provider_order() {
    let content = p0_content();
    let items = history_for(&content, "Probe vsim").await;
    let (body, bytes) = encode(items, true);
    let actual = assistant_content_with(&body, SIG_T1);
    let expected = Value::Array(content);
    assert_eq!(
        serde_json::to_vec(actual).expect("actual content bytes"),
        serde_json::to_vec(&expected).expect("provider content bytes"),
        "w2 selected p0 assistant content is not byte-equal to provider order [{}]",
        fingerprints(&body).join(" | ")
    );
    // `toolu_p0` is a suffix of `srvtoolu_p0`, so the id key is the byte anchor.
    let t1 = byte_pos(&bytes, SIG_T1);
    let search = byte_pos(&bytes, &format!("\"id\":\"{SRV_ID}\""));
    let t2 = byte_pos(&bytes, SIG_T2);
    let tool = byte_pos(&bytes, &format!("\"id\":\"{TOOL_ID}\""));
    assert!(
        t1 < search && search < t2 && t2 < tool,
        "w2 byte order t1={t1} search={search} t2={t2} tool={tool}"
    );
}

#[tokio::test]
async fn wire_order_w3_inactive_d2_keeps_t2_out_of_t1() {
    let items = history_for(&p0_content(), "Probe vsim").await;
    let (body, _) = encode(items, false);
    let flat = fingerprints(&body);
    assert_eq!(
        flat,
        vec![
            "user:text:Probe vsim".to_owned(),
            format!("assistant:thinking:{SIG_T1}"),
            format!("assistant:tool_use:{SRV_ID}"),
            format!("user:tool_result:{SRV_ID}"),
            format!("assistant:thinking:{SIG_T2}"),
            format!("assistant:tool_use:{TOOL_ID}"),
            format!("user:tool_result:{TOOL_ID}"),
        ],
        "w3 inactive D2 merged T2 into T1"
    );
}

#[tokio::test]
async fn wire_order_w4_closed_turn_keeps_turn1_order() {
    let mut items = history_for(&p0_content(), "turn one").await;
    items.push(ConversationItem::user("turn two"));
    items.push(ConversationItem::assistant("plain answer"));
    items.push(ConversationItem::user("turn three"));
    let (body, _) = encode(items, false);
    let flat = fingerprints(&body);
    assert_eq!(
        flat,
        vec![
            "user:text:turn one".to_owned(),
            format!("assistant:thinking:{SIG_T1}"),
            format!("assistant:tool_use:{SRV_ID}"),
            format!("user:tool_result:{SRV_ID}"),
            format!("assistant:thinking:{SIG_T2}"),
            format!("assistant:tool_use:{TOOL_ID}"),
            format!("user:tool_result:{TOOL_ID}"),
            "user:text:turn two".to_owned(),
            "assistant:text:plain answer".to_owned(),
            "user:text:turn three".to_owned(),
        ],
        "w4 closed turn 1 lost provider order in the turn-3 request"
    );
}

/// The Selected arm of w4 (ant lab#48, closed earlier turn). Under the
/// bucketed decoder the turn-1 content becomes ant's `bk2_a` shape
/// `[thinking, thinking, server_tool_use, tool_search_tool_result, tool_use]`,
/// which Messages rejects with 400 "... cannot be modified"; the provider-order
/// twin is accepted.
#[tokio::test]
async fn wire_order_w4_selected_closed_turn_keeps_turn1_bytes() {
    let content = p0_content();
    let mut items = history_for(&content, "turn one").await;
    items.push(ConversationItem::user("turn two"));
    items.push(ConversationItem::assistant("plain answer"));
    items.push(ConversationItem::user("turn three"));
    let (body, _) = encode(items, true);
    let actual = assistant_content_with(&body, SIG_T1);
    let kinds: Vec<&str> = actual
        .as_array()
        .expect("turn-1 content array")
        .iter()
        .map(|block| block.get("type").and_then(Value::as_str).unwrap_or("?"))
        .collect();
    assert_ne!(
        kinds,
        vec![
            "thinking",
            "thinking",
            "server_tool_use",
            "tool_search_tool_result",
            "tool_use"
        ],
        "w4 selected turn 1 is ant's bk2_a bucketed 400 shape [{}]",
        fingerprints(&body).join(" | ")
    );
    assert_eq!(
        serde_json::to_vec(actual).expect("actual content bytes"),
        serde_json::to_vec(&Value::Array(content)).expect("provider content bytes"),
        "w4 selected closed turn 1 is not byte-equal to provider order in the turn-3 request [{}]",
        fingerprints(&body).join(" | ")
    );
}

#[tokio::test]
async fn wire_order_w5_control_shapes_stay_in_provider_order() {
    for (label, content) in [
        ("opus", opus_control_content()),
        ("plain", plain_control_content()),
    ] {
        let items = history_for(&content, "Probe vsim").await;
        let (body, bytes) = encode(items, true);
        let actual = assistant_content_with(&body, SIG_T1);
        assert_eq!(
            actual,
            &Value::Array(content.clone()),
            "w5 {label} control bytes changed [{}]",
            fingerprints(&body).join(" | ")
        );
        let t1 = byte_pos(&bytes, SIG_T1);
        let tool = byte_pos(&bytes, TOOL_ID);
        assert!(t1 < tool, "w5 {label} thinking follows the client tool");
        if label == "opus" {
            let search = byte_pos(&bytes, SRV_ID);
            assert!(
                t1 < search && search < tool,
                "w5 opus control reordered search"
            );
            assert!(
                !bytes
                    .windows(SIG_T2.len())
                    .any(|window| window == SIG_T2.as_bytes()),
                "w5 opus control invented a second thinking block"
            );
        }
    }
}
