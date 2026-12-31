use std::collections::VecDeque;
use std::time::Duration;

use eventsource_stream::Eventsource;
use futures_util::{StreamExt, stream};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use serde_json::{Value, json};
use xai_grok_sampling_types::request_validation::validate_and_encode_messages_request;
use xai_grok_sampling_types::{ConversationItem, ConversationRequest, ToolExposure, ToolSpec};

use crate::events::SamplingEvent;
use crate::stream::messages::stream_messages_tracked;
use crate::types::RequestId;

const MODEL: &str = "claude-opus-5.5";
const MAX_BLOCKS: usize = 12;
const CASES: u32 = 256;
const SEED: [u8; 32] = [47; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Thinking,
    RedactedThinking,
    Text,
    ServerToolUse,
    ToolSearchToolResult,
    ToolUse,
    OmittedThinking,
}

#[derive(Clone, Debug)]
struct Case {
    kinds: Vec<Kind>,
    payload: String,
    deltas: bool,
    chunk_bytes: usize,
}

fn complete_searches(kinds: &[Kind], serial: bool) -> bool {
    let mut open = 0;
    for kind in kinds {
        match kind {
            Kind::ServerToolUse => {
                open += 1;
                if serial && open > 1 {
                    return false;
                }
            }
            Kind::ToolSearchToolResult if open > 0 => open -= 1,
            Kind::ToolSearchToolResult => return false,
            _ => {}
        }
    }
    open == 0
}

fn captured_shape(kinds: &[Kind]) -> bool {
    let mut client_seen = false;
    complete_searches(kinds, true)
        && kinds.iter().all(|kind| match kind {
            Kind::ToolUse => {
                client_seen = true;
                true
            }
            Kind::Text => true,
            Kind::Thinking | Kind::ServerToolUse | Kind::ToolSearchToolResult => !client_seen,
            Kind::RedactedThinking | Kind::OmittedThinking => false,
        })
}

fn case_strategy(alphabet: Vec<Kind>, captured: bool) -> impl Strategy<Value = Case> {
    let shape = prop::collection::vec(prop::sample::select(alphabet), 0..=MAX_BLOCKS).prop_filter(
        "complete, uniquely paired search blocks",
        move |kinds| {
            if captured {
                captured_shape(kinds)
            } else {
                complete_searches(kinds, false)
            }
        },
    );
    let payload = prop::collection::vec(
        prop::sample::select(vec!['a', '\n', '\0', '"', '\\', 'é', '\u{301}', '🦀']),
        0..=16,
    )
    .prop_map(|chars| chars.into_iter().collect::<String>());
    (shape, payload, any::<bool>(), 1usize..=32).prop_map(
        |(kinds, payload, deltas, chunk_bytes)| Case {
            kinds,
            payload,
            deltas,
            chunk_bytes,
        },
    )
}

fn signed_alphabet() -> Vec<Kind> {
    vec![
        Kind::Thinking,
        Kind::Text,
        Kind::ServerToolUse,
        Kind::ToolSearchToolResult,
        Kind::ToolUse,
    ]
}

// Every kind except OmittedThinking (F-D, out of scope for the redacted fix).
fn redacted_alphabet() -> Vec<Kind> {
    let mut kinds = signed_alphabet();
    kinds.push(Kind::RedactedThinking);
    kinds
}

fn all_alphabet() -> Vec<Kind> {
    let mut kinds = signed_alphabet();
    kinds.extend([Kind::RedactedThinking, Kind::OmittedThinking]);
    kinds
}

fn client_block(index: usize, payload: &str) -> Value {
    json!({"type":"tool_use", "id":format!("toolu_{index}"), "name":"probe",
        "input":{"value":payload}})
}

fn provider_content(case: &Case) -> Vec<Value> {
    let mut open = VecDeque::new();
    let mut blocks = Vec::new();
    let mut searches = 0;
    for (index, kind) in case.kinds.iter().enumerate() {
        let raw = match kind {
            Kind::Thinking | Kind::OmittedThinking => json!({
                "type":"thinking",
                "thinking":if *kind == Kind::OmittedThinking { String::new() }
                    else { format!("reason-{index}-{}", case.payload) },
                "signature":format!("sig-{index}-{}", case.payload),
            }),
            Kind::RedactedThinking => json!({"type":"redacted_thinking",
                "data":format!("redacted-{index}-{}", case.payload)}),
            Kind::Text => json!({"type":"text", "text":format!("text-{index}-{}", case.payload)}),
            Kind::ServerToolUse => {
                let id = format!("srvtoolu_{index}");
                open.push_back(id.clone());
                let (name, input) = if searches % 2 == 0 {
                    ("tool_search_tool_regex", json!({"pattern":case.payload}))
                } else {
                    ("tool_search_tool_bm25", json!({"query":case.payload}))
                };
                searches += 1;
                json!({"type":"server_tool_use", "id":id, "name":name, "input":input})
            }
            Kind::ToolSearchToolResult => json!({"type":"tool_search_tool_result",
                "tool_use_id":open.pop_front().expect("generator pairs search results"),
                "content":{"type":"tool_search_tool_search_result",
                    "tool_references":[{"type":"tool_reference","tool_name":"probe"}]}}),
            Kind::ToolUse => client_block(index, &case.payload),
        };
        blocks.push(raw);
    }
    assert!(
        open.is_empty(),
        "generator leaves no unanswered server search"
    );
    if !case.kinds.contains(&Kind::ToolUse) {
        blocks.push(client_block(case.kinds.len(), &case.payload));
    }
    blocks
}

fn fragments(text: &str) -> [&str; 2] {
    let middle = text
        .char_indices()
        .nth(text.chars().count() / 2)
        .map_or(0, |(i, _)| i);
    let (left, right) = text.split_at(middle);
    [left, right]
}

fn wire_events(content: &[Value], deltas: bool) -> Vec<Value> {
    let mut frames = vec![json!({"type":"message_start", "message":{
        "id":"msg_contract", "type":"message", "role":"assistant", "content":[],
        "model":MODEL, "stop_reason":null, "stop_sequence":null,
        "usage":{"input_tokens":10,"output_tokens":0}}})];
    for (index, raw) in content.iter().enumerate() {
        let mut start = raw.clone();
        let mut updates = Vec::new();
        if deltas {
            match raw["type"].as_str().unwrap() {
                "thinking" => {
                    start["thinking"] = json!("");
                    start["signature"] = json!("");
                    for thinking in fragments(raw["thinking"].as_str().unwrap()) {
                        updates.push(json!({"type":"thinking_delta", "thinking":thinking,
                            "estimated_tokens":null}));
                    }
                    updates.push(json!({"type":"signature_delta", "signature":raw["signature"]}));
                }
                "text" => {
                    start["text"] = json!("");
                    for text in fragments(raw["text"].as_str().unwrap()) {
                        updates.push(json!({"type":"text_delta", "text":text}));
                    }
                }
                "tool_use" | "server_tool_use" => {
                    start["input"] = json!({});
                    let input = serde_json::to_string(&raw["input"]).unwrap();
                    for partial_json in fragments(&input) {
                        updates
                            .push(json!({"type":"input_json_delta", "partial_json":partial_json}));
                    }
                }
                _ => {}
            }
        }
        frames.push(json!({"type":"content_block_start", "index":index, "content_block":start}));
        for delta in updates {
            frames.push(json!({"type":"content_block_delta", "index":index, "delta":delta}));
        }
        frames.push(json!({"type":"content_block_stop", "index":index}));
    }
    frames.push(
        json!({"type":"message_delta", "delta":{"stop_reason":"tool_use", "stop_sequence":null},
        "usage":{"output_tokens":20}}),
    );
    frames.push(json!({"type":"message_stop"}));
    frames
}

fn contract_request(provider: &[Value]) -> ConversationRequest {
    ConversationRequest {
        model: Some(MODEL.into()),
        tools: vec![ToolSpec {
            name: "probe".into(),
            description: None,
            parameters: json!({"type":"object","properties":{"value":{"type":"string"}}}),
            exposure: ToolExposure::Deferred,
            namespace: None,
        }],
        server_tools: Some(if provider.iter().any(|block| block["name"] == "tool_search_tool_bm25") {
            vec!["tool_search_tool_bm25_20251119".into(), "tool_search_tool_regex_20251119".into()]
        } else {
            vec!["tool_search_tool_regex_20251119".into()]
        }),
        ..Default::default()
    }
}

async fn encoded_replay(
    provider: &[Value],
    wire_frames: &[Value],
    chunk_bytes: usize,
    request: ConversationRequest,
) -> Value {
    encoded_replay_with_tail(provider, wire_frames, chunk_bytes, request, Vec::new()).await
}

// Same as encoded_replay, with items appended after the tool results; a later
// assistant answer plus a new user turn makes the streamed response an older message.
async fn encoded_replay_with_tail(
    provider: &[Value],
    wire_frames: &[Value],
    chunk_bytes: usize,
    mut request: ConversationRequest,
    tail: Vec<ConversationItem>,
) -> Value {
    let mut sse = String::new();
    for frame in wire_frames {
        sse.push_str(&format!(
            "event: {}\ndata: {}\n\n",
            frame["type"].as_str().unwrap(),
            frame
        ));
    }
    let chunks = sse
        .as_bytes()
        .chunks(chunk_bytes)
        .map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec()))
        .collect::<Vec<_>>();
    let frames = stream::iter(chunks)
        .eventsource()
        .map(|frame| {
            let frame = frame.expect("fixture SSE must decode");
            crate::client::parse_messages_stream_event(&frame.data)
        })
        .boxed();
    let events = stream_messages_tracked(
        frames,
        None,
        RequestId::from("order-contract"),
        Duration::from_secs(1),
        None,
    )
    .collect::<Vec<_>>()
    .await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SamplingEvent::Failed { .. })),
        "MODELLING_OR_PIPELINE_FAILURE: {events:?}"
    );
    let mut completed = events.iter().filter_map(|event| match event {
        SamplingEvent::Completed { response, .. } => Some(response),
        _ => None,
    });
    let response = completed.next().expect("fixture response must complete");
    assert!(
        completed.next().is_none(),
        "one fixture response has one completion"
    );
    let stored = serde_json::to_vec(&response.items).unwrap();
    let reloaded: Vec<ConversationItem> = serde_json::from_slice(&stored).unwrap();
    let mut items = vec![ConversationItem::user("replay-order probe")];
    items.extend(reloaded);
    for raw in provider {
        if raw["type"] == "tool_use" {
            items.push(ConversationItem::tool_result(
                raw["id"].as_str().unwrap(),
                "probe result",
            ));
        }
    }
    items.extend(tail);
    request.items = items;
    assert!(
        request.native_history.is_none() && request.native_bound_preparation.is_none(),
        "Inactive builder must not be replaced by a Selected test plan"
    );
    let encoded = validate_and_encode_messages_request(
        &xai_grok_sampling_types::build_messages_request(&request),
    )
    .unwrap();
    serde_json::from_slice(encoded.as_bytes()).unwrap()
}

fn replayed_content(body: &Value) -> Vec<Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| {
            let assistant = message["role"] == "assistant";
            message["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(move |block| {
                    assistant
                        || (block["type"] == "tool_result"
                            && block["tool_use_id"]
                                .as_str()
                                .is_some_and(|id| id.starts_with("srvtoolu_")))
                })
                .map(|block| {
                    let mut block = block.clone();
                    block.as_object_mut().unwrap().remove("cache_control");
                    block
                })
        })
        .collect()
}

async fn replay(case: &Case) -> (Vec<Value>, Vec<Value>) {
    replay_at(case, Position::Latest).await
}

/// Where the streamed response sits in the replayed request.
#[derive(Clone, Copy, Debug)]
enum Position {
    /// The latest assistant message (the next tool_result request).
    Latest,
    /// An older assistant message: a later answer and a new user turn follow it.
    Older,
}

async fn replay_at(case: &Case, position: Position) -> (Vec<Value>, Vec<Value>) {
    let provider = provider_content(case);
    let tail = match position {
        Position::Latest => Vec::new(),
        Position::Older => vec![
            ConversationItem::assistant("later-turn answer"),
            ConversationItem::user("later-turn question"),
        ],
    };
    let body = encoded_replay_with_tail(
        &provider,
        &wire_events(&provider, case.deltas),
        case.chunk_bytes,
        contract_request(&provider),
        tail,
    )
    .await;
    (provider, replayed_content(&body))
}

// The oracle translates only D2's two documented block kinds, never the assembled IR.
fn d2_oracle(provider: &[Value]) -> Vec<Value> {
    provider
        .iter()
        .map(|raw| match raw["type"].as_str().unwrap() {
            "server_tool_use" => json!({"type":"tool_use", "id":raw["id"],
            "name":raw["name"], "input":raw["input"]}),
            "tool_search_tool_result" => {
                json!({"type":"tool_result", "tool_use_id":raw["tool_use_id"],
            "content":raw["content"]["tool_references"]})
            }
            _ => raw.clone(),
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Property {
    P1,
    P2,
    P3,
}

fn project(blocks: &[Value], property: Property) -> Vec<Value> {
    blocks
        .iter()
        .filter(|block| {
            let kind = block["type"].as_str().unwrap();
            match property {
                Property::P1 => matches!(kind, "thinking" | "redacted_thinking"),
                Property::P2 => matches!(
                    kind,
                    "thinking" | "redacted_thinking" | "tool_use" | "tool_result"
                ),
                Property::P3 => true,
            }
        })
        .cloned()
        .collect()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn check_generated(property: Property, alphabet: Vec<Kind>, captured: bool, canonical: bool) {
    check_generated_at(property, alphabet, captured, canonical, &[Position::Latest]);
}

fn check_generated_at(
    property: Property,
    alphabet: Vec<Kind>,
    captured: bool,
    canonical: bool,
    positions: &[Position],
) {
    let strategy =
        case_strategy(alphabet, captured).prop_filter("canonical text control", move |case| {
            if !canonical {
                return true;
            }
            let texts: Vec<_> = case
                .kinds
                .iter()
                .enumerate()
                .filter(|(_, kind)| **kind == Kind::Text)
                .collect();
            texts.len() <= 1
                && texts.first().is_none_or(|(index, _)| {
                    case.kinds
                        .iter()
                        .take(*index)
                        .all(|kind| *kind != Kind::ToolUse)
                        && case
                            .kinds
                            .iter()
                            .skip(index + 1)
                            .all(|kind| *kind == Kind::ToolUse)
                })
        });
    let mut runner = TestRunner::new_with_rng(
        Config {
            cases: CASES,
            max_shrink_iters: 4096,
            failure_persistence: None,
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &SEED),
    );
    let rt = runtime();
    let outcome = runner.run(&strategy, |case| {
        for &position in positions {
            let (provider, replayed) = rt.block_on(replay_at(&case, position));
            let expected = project(&d2_oracle(&provider), property);
            let observed = project(&replayed, property);
            prop_assert_eq!(
                &observed,
                &expected,
                "PROPERTY_COUNTEREXAMPLE {:?} {:?}: provider={} replay={}",
                property,
                position,
                serde_json::to_string(&provider).unwrap(),
                serde_json::to_string(&replayed).unwrap()
            );
        }
        Ok(())
    });
    if let Err(counterexample) = outcome {
        panic!("PROPERTY_COUNTEREXAMPLE {property:?}: {counterexample}");
    }
}

#[test]
fn p2_parallel_search_pairs() {
    let rt = runtime();
    for count in 1..=3 {
        for thinking in [false, true] {
            let mut kinds = Vec::new();
            if thinking {
                kinds.push(Kind::Thinking);
            }
            for _ in 0..count {
                kinds.push(Kind::ServerToolUse);
                if thinking {
                    kinds.push(Kind::Thinking);
                }
            }
            kinds.extend(std::iter::repeat_n(Kind::ToolSearchToolResult, count));
            if thinking {
                kinds.push(Kind::Thinking);
            }
            kinds.push(Kind::ToolUse);
            for deltas in [false, true] {
                let case = Case {
                    kinds: kinds.clone(),
                    payload: "é\n\"\\🦀".into(),
                    deltas,
                    chunk_bytes: 7,
                };
                for reverse in [false, true] {
                    let mut provider = provider_content(&case);
                    if reverse {
                        let start = provider
                            .iter()
                            .position(|block| block["type"] == "tool_search_tool_result")
                            .unwrap();
                        provider[start..start + count].reverse();
                    }
                    let body = rt.block_on(encoded_replay(
                        &provider,
                        &wire_events(&provider, deltas),
                        case.chunk_bytes,
                        contract_request(&provider),
                    ));
                    if count == 1 && !reverse {
                        println!(
                            "D2_SINGLE_SEARCH_CONTROL thinking={thinking} deltas={deltas} body={body}"
                        );
                    }
                    let replayed = replayed_content(&body);
                    for property in [Property::P1, Property::P2, Property::P3] {
                        assert_eq!(
                            project(&replayed, property),
                            project(&d2_oracle(&provider), property),
                            "PROPERTY_COUNTEREXAMPLE F-E {property:?}: count={count} thinking={thinking} deltas={deltas} reverse={reverse}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn captured_regex_search_assembly_and_d2_replay() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/messages-order/claude-opus-5.5-regex-search.json"
    ))
    .unwrap();
    let provider = fixture["content"].as_array().unwrap();
    let frames = fixture["frames"].as_array().unwrap();
    let rt = runtime();
    let parsed = frames.iter().map(|frame| {
        crate::client::parse_messages_stream_event(&frame.to_string())
    }).collect::<Vec<_>>();
    let events = rt.block_on(stream_messages_tracked(
        stream::iter(parsed).boxed(), None, RequestId::from("regex-capture"),
        Duration::from_secs(1), None,
    ).collect::<Vec<_>>());
    let response = events.iter().find_map(|event| match event {
        SamplingEvent::Completed { response, .. } => Some(response),
        _ => None,
    }).expect("captured regex response completes");
    let discovery = response.items.iter().filter_map(ConversationItem::discovery).collect::<Vec<_>>();
    assert_eq!(discovery.iter().map(|item| item.raw().clone()).collect::<Vec<_>>(), provider[..2]);
    assert_eq!(discovery[0].call_id(), discovery[1].call_id());
    let displays = events.iter().filter_map(|event| match event {
        SamplingEvent::MessagesToolSearchDisplay { item, .. } => Some(item),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(displays, discovery);
    let mut request = contract_request(provider);
    request.tools[0].name = "fleet__storage_volume_size".into();
    request.tools[0].parameters = fixture["tools"][0]["input_schema"].clone();
    let body = rt.block_on(encoded_replay(provider, frames, 3, request));
    assert_eq!(replayed_content(&body), d2_oracle(provider));
    assert_eq!(discovery[0].text_summary(), "[tool_search regex] \"^fleet__storage_volume_size$\"");
}

#[test]
fn captured_parallel_search_encoded_request() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/messages-order/claude-opus-5.5-parallel-search.json"
    ))
    .unwrap();
    let provider = fixture["content"].as_array().unwrap();
    let request = ConversationRequest {
        model: Some(fixture["model"].as_str().unwrap().into()),
        tools: fixture["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| ToolSpec {
                name: tool["name"].as_str().unwrap().into(),
                description: tool["description"].as_str().map(str::to_owned),
                parameters: tool["input_schema"].clone(),
                exposure: ToolExposure::Deferred,
                namespace: None,
            })
            .collect(),
        server_tools: Some(vec!["tool_search_tool_bm25_20251119".into()]),
        ..Default::default()
    };
    let body = runtime().block_on(encoded_replay(
        provider,
        fixture["frames"].as_array().unwrap(),
        7,
        request,
    ));
    let replayed = replayed_content(&body);
    let expected = d2_oracle(provider);
    for property in [Property::P1, Property::P2] {
        assert_eq!(
            project(&replayed, property),
            project(&expected, property),
            "captured F-E {property:?} must retain every search pair and protected thinking"
        );
    }
    let messages = body["messages"].as_array().unwrap();
    let call_message = messages
        .iter()
        .position(|message| {
            message["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block["id"] == provider[2]["id"])
        })
        .unwrap();
    let blocks = |message: &Value| {
        message["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| {
                let mut block = block.clone();
                block.as_object_mut().unwrap().remove("cache_control");
                block
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(messages[call_message]["role"], "assistant");
    assert_eq!(
        blocks(&messages[call_message]),
        vec![
            expected[0].clone(),
            expected[2].clone(),
            expected[3].clone()
        ]
    );
    assert_eq!(messages[call_message + 1]["role"], "user");
    assert_eq!(
        blocks(&messages[call_message + 1]),
        vec![expected[4].clone(), expected[5].clone()]
    );
    let texts = replayed
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        vec![format!(
            "{}\n{}",
            provider[1]["text"].as_str().unwrap(),
            provider[7]["text"].as_str().unwrap()
        )],
        "the existing F-B text aggregation is outside this fix"
    );
}

#[test]
fn p1_signed_thinking_bytes() {
    check_generated(Property::P1, signed_alphabet(), false, false);
}

#[test]
fn p2_captured_order() {
    check_generated(Property::P2, signed_alphabet(), true, false);
}

#[test]
fn p3_canonical_order() {
    check_generated(Property::P3, signed_alphabet(), true, true);
}

#[test]
fn p1_redacted_thinking_blocks() {
    check_generated_at(
        Property::P1,
        redacted_alphabet(),
        false,
        false,
        &[Position::Latest, Position::Older],
    );
}

#[test]
fn p1_redacted_thinking_exhaustive() {
    let rt = runtime();
    let (mut shapes_seen, mut with_redacted, mut checked) = (0usize, 0usize, 0usize);
    shapes(&redacted_alphabet(), 4, |kinds| {
        shapes_seen += 1;
        with_redacted += usize::from(kinds.contains(&Kind::RedactedThinking));
        for deltas in [false, true] {
            for position in [Position::Latest, Position::Older] {
                let case = Case {
                    kinds: kinds.clone(),
                    payload: "".into(),
                    deltas,
                    chunk_bytes: 11,
                };
                let (provider, replayed) = rt.block_on(replay_at(&case, position));
                assert_eq!(
                    project(&replayed, Property::P1),
                    project(&d2_oracle(&provider), Property::P1),
                    "PROPERTY_COUNTEREXAMPLE P1 {position:?}: {case:?}"
                );
                checked += 1;
            }
        }
    });
    println!(
        "EXHAUSTIVE_REDACTED_P1 alphabet={:?} max_prefix=4 shapes={shapes_seen} with_redacted={with_redacted} checked={checked} feeds=2 positions=[Latest, Older]",
        redacted_alphabet()
    );
    assert!(
        with_redacted > 0,
        "the bounded run must contain redacted shapes"
    );
}

#[test]
#[ignore = "F-D: signature-only (omitted) thinking is dropped; out of scope for the redacted_thinking fix (see p1_omitted_thinking). Redacted coverage: p1_redacted_thinking_blocks"]
fn p1_all_protected_blocks() {
    check_generated(Property::P1, all_alphabet(), false, false);
}

#[test]
#[ignore = "Signed thinking with empty text is dropped; run the verify skill"]
fn p1_omitted_thinking() {
    check_generated(
        Property::P1,
        vec![Kind::OmittedThinking, Kind::ToolUse],
        false,
        false,
    );
}

#[test]
#[ignore = "Client tool calls before later reasoning/search move to the trailing Assistant"]
fn p2_client_interleaving() {
    check_generated(Property::P2, signed_alphabet(), false, false);
}

#[test]
#[ignore = "Full P2 includes the unresolved protected-block and interleaving findings"]
fn p2_all_anchor_order() {
    check_generated(Property::P2, all_alphabet(), false, false);
}

#[test]
#[ignore = "F-B: text blocks are aggregated or reordered; run the verify skill"]
fn p3_text_order() {
    check_generated(Property::P3, signed_alphabet(), true, false);
}

#[test]
#[ignore = "Full P3 includes F-A/F-B and any additional bounded fidelity findings"]
fn p3_all_block_order() {
    check_generated(Property::P3, all_alphabet(), false, false);
}

fn shapes(alphabet: &[Kind], max_len: usize, mut visit: impl FnMut(Vec<Kind>)) {
    for length in 0..=max_len {
        for mut code in 0..alphabet.len().pow(length as u32) {
            let mut kinds = Vec::new();
            for _ in 0..length {
                kinds.push(*alphabet.get(code % alphabet.len()).unwrap());
                code /= alphabet.len();
            }
            if complete_searches(&kinds, false) {
                visit(kinds);
            }
        }
    }
}

#[test]
fn captured_shapes_exhaustive() {
    let rt = runtime();
    let mut checked = 0;
    shapes(&signed_alphabet(), 6, |kinds| {
        if !captured_shape(&kinds) {
            return;
        }
        for deltas in [false, true] {
            let case = Case {
                kinds: kinds.clone(),
                payload: "é\n\"\\🦀".into(),
                deltas,
                chunk_bytes: 7,
            };
            let (provider, replayed) = rt.block_on(replay(&case));
            for property in [Property::P1, Property::P2] {
                assert_eq!(
                    project(&replayed, property),
                    project(&d2_oracle(&provider), property),
                    "PROPERTY_COUNTEREXAMPLE {property:?}: {case:?}"
                );
            }
            checked += 1;
        }
    });
    println!("EXHAUSTIVE_CAPTURE_GUARDS checked={checked} max_prefix=6 max_response=7 feeds=2");
}

fn finding(kinds: &[Kind], property: Property) -> &'static str {
    if kinds.contains(&Kind::RedactedThinking) {
        return "F-A";
    }
    if kinds.contains(&Kind::OmittedThinking) {
        return "F-D";
    }
    if matches!(property, Property::P3) && kinds.contains(&Kind::Text) {
        return "F-B";
    }
    let mut client_seen = false;
    let mut open = 0;
    let mut overlapping = false;
    for kind in kinds {
        match kind {
            Kind::ToolUse => client_seen = true,
            Kind::Thinking | Kind::ServerToolUse | Kind::ToolSearchToolResult if client_seen => {
                return "F-C";
            }
            _ => {}
        }
        match kind {
            Kind::ServerToolUse => {
                open += 1;
                overlapping |= open > 1;
            }
            Kind::ToolSearchToolResult => open -= 1,
            _ => {}
        }
    }
    if overlapping { "F-E" } else { "UNCLASSIFIED" }
}

#[test]
#[ignore = "Exhaustive full-contract check must fail on the recorded findings; run explicitly"]
fn full_contract_exhaustive() {
    let rt = runtime();
    let mut checked = 0;
    let mut failures = [0usize; 3];
    let mut first = std::collections::BTreeMap::new();
    shapes(&all_alphabet(), 4, |kinds| {
        for deltas in [false, true] {
            let case = Case {
                kinds: kinds.clone(),
                payload: "".into(),
                deltas,
                chunk_bytes: 11,
            };
            let (provider, replayed) = rt.block_on(replay(&case));
            let expected = d2_oracle(&provider);
            for (index, property) in [Property::P1, Property::P2, Property::P3]
                .into_iter()
                .enumerate()
            {
                if project(&replayed, property) != project(&expected, property) {
                    *failures.get_mut(index).unwrap() += 1;
                    let label = finding(&kinds, property);
                    let witness = first
                        .entry((index, label))
                        .or_insert_with(|| (case.clone(), provider.clone(), replayed.clone()));
                    if provider.len() < witness.1.len() {
                        *witness = (case.clone(), provider.clone(), replayed.clone());
                    }
                }
            }
            checked += 1;
        }
    });
    for ((property, label), (case, provider, replayed)) in first {
        println!(
            "BOUNDED_FINDING P{} {label} case={case:?} provider={provider} replay={replayed}",
            property + 1,
            provider = serde_json::to_string(&provider).unwrap(),
            replayed = serde_json::to_string(&replayed).unwrap()
        );
    }
    println!(
        "EXHAUSTIVE_FULL_CONTRACT checked={checked} max_prefix=4 max_response=5 feeds=2 failures={failures:?}"
    );
    assert_eq!(
        failures, [0; 3],
        "PROPERTY_COUNTEREXAMPLE exhaustive P1/P2/P3"
    );
}
