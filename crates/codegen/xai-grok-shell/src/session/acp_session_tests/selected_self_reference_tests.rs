use super::*;
use std::sync::LazyLock;

tokio::task_local! {
    static SYNTHETIC_SESSION: ();
    static REPLAY_SCENARIO: ReplayScenario;
    pub(crate) static SELECTED_BOUND_DECLARATIONS: std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>>;
    pub(crate) static SELECTED_CLEAR_REGEX_AFTER_FIRST_BUILD: bool;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplayScenario {
    Normal,
    Regex,
    UndeclaredRegex,
    MixedUnknown,
    Retry,
    RegexRetry,
    ResumeAuxiliary,
    Authority,
    CollisionBm25,
    CollisionPlaceholder,
    OldFNew,
    N15Rewrite,
    N15PlaceholderRewrite,
}

pub(super) fn fixture_info() -> Option<crate::session::info::Info> {
    SYNTHETIC_SESSION
        .try_with(|_| crate::session::info::Info {
            id: acp::SessionId::new("selected-public-fixture"),
            cwd: "fixture-workspace".into(),
        })
        .ok()
}

static FIXTURE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("selected_self_reference_fixture.json")).unwrap()
});

fn raw_pairs(control: bool, placeholder: bool) -> Vec<Value> {
    let mut blocks = FIXTURE["sonnet"]["req_0003_response"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| {
            matches!(
                block["type"].as_str(),
                Some("server_tool_use" | "tool_search_tool_result")
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    if control {
        let haiku = &FIXTURE["haiku_control"];
        blocks[0]["id"] = haiku["first_search_id"].clone();
        blocks[1]["id"] = haiku["second_search_id"].clone();
        blocks[2]["tool_use_id"] = haiku["first_search_id"].clone();
        blocks[3]["tool_use_id"] = haiku["second_search_id"].clone();
        blocks[3]["content"]["tool_references"] = Value::Array(
            haiku["second_referenced_tool_names"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| json!({"type":"tool_reference","tool_name":name}))
                .collect(),
        );
    }
    if placeholder {
        blocks[3]["content"]["tool_references"][3]["tool_name"] = json!("DeferredToolPlaceholder");
    }
    blocks
}

fn response(blocks: &[Value]) -> ScriptedResponse {
    let mut frames = vec![json!({"type":"message_start","message":{
        "id":"msg_selected_fixture","type":"message","role":"assistant","model":"test",
        "content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}
    }})];
    for (index, block) in blocks.iter().enumerate() {
        let mut start = block.clone();
        if block["type"] == "server_tool_use" {
            start["input"] = json!({});
        }
        frames.push(json!({"type":"content_block_start","index":index,"content_block":start}));
        if block["type"] == "server_tool_use" {
            frames.push(json!({"type":"content_block_delta","index":index,"delta":{
                "type":"input_json_delta","partial_json":block["input"].to_string()
            }}));
        }
        frames.push(json!({"type":"content_block_stop","index":index}));
    }
    frames.extend([
        json!({"type":"content_block_start","index":blocks.len(),"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":blocks.len(),"delta":{"type":"text_delta","text":"synthetic search complete"}}),
        json!({"type":"content_block_stop","index":blocks.len()}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":4}}),
        json!({"type":"message_stop"}),
    ]);
    native_history_script(frames)
}

async fn selected_install_fixture_tools(
    actor: &Arc<SessionActor>,
) -> Arc<std::sync::atomic::AtomicUsize> {
    let immediate = FIXTURE["request_tools"]["immediate_names"]
        .as_array()
        .unwrap();
    actor.agent.replace(
        super::super::support::test_agent_with_tools(vec![
            xai_grok_tools::registry::types::ToolConfig::for_tool::<
                xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
            >()
            .with_name(immediate[0].as_str().unwrap()),
            xai_grok_tools::registry::types::ToolConfig::for_tool::<
                xai_grok_tools::implementations::grok_build::list_dir::ListDirTool,
            >()
            .with_name(immediate[1].as_str().unwrap()),
        ])
        .await,
    );
    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for name in FIXTURE["request_tools"]["deferred_fixture_names"]
        .as_array()
        .unwrap()
    {
        let name = name.as_str().unwrap();
        actor
            .agent
            .borrow()
            .tool_bridge()
            .register_mcp_tools(
                name.into(),
                U5aClientTool {
                    name,
                    kind: xai_grok_tools::types::tool::ToolKind::Other,
                    executions: executions.clone(),
                },
                Some(json!({"type":"object","properties":{},"additionalProperties":false})),
            )
            .unwrap();
    }
    executions
}

async fn replay(control: bool, placeholder: bool) -> Vec<u8> {
    let server = MockInferenceServer::start().await.unwrap();
    server.set_capture_request_bytes(true);
    let scenario = REPLAY_SCENARIO
        .try_with(|value| *value)
        .unwrap_or(ReplayScenario::Normal);
    let mut expected = raw_pairs(control, placeholder);
    if matches!(
        scenario,
        ReplayScenario::Regex
            | ReplayScenario::UndeclaredRegex
            | ReplayScenario::RegexRetry
            | ReplayScenario::OldFNew
    ) {
        expected[1]["name"] = json!("tool_search_tool_regex");
        expected[1]["input"] = json!({"pattern":"fleet.*"});
        expected[3]["content"]["tool_references"][3]["tool_name"] = json!("tool_search_tool_regex");
    }
    if scenario == ReplayScenario::CollisionPlaceholder {
        expected[3]["content"]["tool_references"][3]["tool_name"] =
            json!("DeferredToolPlaceholder");
    }
    if scenario == ReplayScenario::MixedUnknown {
        expected[3]["content"]["tool_references"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"tool_reference","tool_name":"departed_tool"}));
    }
    server.enqueue_response("/v1/messages", response(&expected));
    server.enqueue_response(
        "/v1/messages",
        super::super::length_salvage_tests::messages_stop_sse("replay complete"),
    );
    let session = stale_history_session(&server).await;
    let actor = &session.actor;
    if matches!(
        scenario,
        ReplayScenario::Regex
            | ReplayScenario::UndeclaredRegex
            | ReplayScenario::RegexRetry
            | ReplayScenario::Authority
    ) {
        let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
        sampling.server_tools = Some(vec!["tool_search_tool_regex_20251119".into()]);
        actor.chat_state_handle.update_sampling_config(sampling);
    }
    let immediate = FIXTURE["request_tools"]["immediate_names"]
        .as_array()
        .unwrap();
    let executions = selected_install_fixture_tools(actor).await;
    let collision = match scenario {
        ReplayScenario::CollisionBm25 => Some("tool_search_tool_bm25"),
        ReplayScenario::CollisionPlaceholder => Some("DeferredToolPlaceholder"),
        _ => None,
    };
    if let Some(name) = collision {
        actor
            .agent
            .borrow()
            .tool_bridge()
            .register_mcp_tools(
                name.into(),
                SelectedClientTool {
                    name,
                    executions: executions.clone(),
                },
                Some(json!({"type":"object","properties":{},"additionalProperties":false})),
            )
            .unwrap();
    }
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        actor.current_row_native_history().await,
        NativeHistoryRequirement::Selected
    );
    run_native_history_prompt(actor, "selected fixture search", "selected-fixture-first")
        .await
        .unwrap();
    let checkpoint = actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let source = checkpoint
        .source
        .ordered_blocks
        .iter()
        .filter_map(|block| {
            let raw: Value =
                serde_json::from_slice(&checkpoint.blobs[&block.block.digest]).unwrap();
            matches!(
                raw["type"].as_str(),
                Some("server_tool_use" | "tool_search_tool_result")
            )
            .then_some(raw)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        source, expected,
        "provider pairs persisted verbatim before Selected preparation"
    );
    if scenario == ReplayScenario::UndeclaredRegex {
        let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
        sampling.server_tools = None;
        actor.chat_state_handle.update_sampling_config(sampling);
    }
    if scenario == ReplayScenario::ResumeAuxiliary {
        selected_auxiliary_keeps_inactive_policy(actor).await;
        let reloaded = selected_flush_and_reload(&session).await;
        assert!(reloaded.source == checkpoint.source && reloaded.identity == checkpoint.identity);
    }
    if matches!(scenario, ReplayScenario::Retry | ReplayScenario::RegexRetry) {
        selected_retry_prompt(actor, scenario == ReplayScenario::RegexRetry).await;
    } else {
        run_native_history_prompt(actor, "selected fixture replay", "selected-fixture-next")
            .await
            .unwrap();
    }
    let requests = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/v1/messages")
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 2);
    let body = requests[1].body.as_ref().unwrap();
    let declarations = body["tools"].as_array().unwrap();
    assert!(
        declarations
            .iter()
            .any(|tool| tool["name"] == "tool_search_tool_bm25"
                && tool["type"] == "tool_search_tool_bm25_20251119")
    );
    assert!(
        declarations
            .iter()
            .any(|tool| tool["name"] == "DeferredToolPlaceholder")
    );
    if matches!(
        scenario,
        ReplayScenario::Regex
            | ReplayScenario::UndeclaredRegex
            | ReplayScenario::RegexRetry
            | ReplayScenario::OldFNew
    ) {
        assert_eq!(
            declarations
                .iter()
                .any(|tool| tool["name"] == "tool_search_tool_regex"),
            scenario == ReplayScenario::Regex
        );
    }
    for name in FIXTURE["request_tools"]["deferred_fixture_names"]
        .as_array()
        .unwrap()
    {
        assert!(
            declarations
                .iter()
                .any(|tool| tool["name"] == *name && tool["defer_loading"] == true)
        );
    }
    for name in immediate {
        assert!(
            declarations
                .iter()
                .any(|tool| tool["name"] == *name && tool.get("defer_loading").is_none())
        );
    }
    let blocks = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .collect::<Vec<_>>();
    let native = blocks
        .iter()
        .filter(|block| {
            matches!(
                block["type"].as_str(),
                Some("server_tool_use" | "tool_search_tool_result")
            )
        })
        .map(|block| (*block).clone())
        .collect::<Vec<_>>();
    let first = native
        .iter()
        .filter(|block| {
            block["id"] == expected[0]["id"] || block["tool_use_id"] == expected[0]["id"]
        })
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        first,
        vec![expected[0].clone(), expected[2].clone()],
        "the independently fully backed first group survives"
    );
    let demoted = matches!(
        scenario,
        ReplayScenario::UndeclaredRegex
            | ReplayScenario::MixedUnknown
            | ReplayScenario::RegexRetry
            | ReplayScenario::OldFNew
    );
    if demoted {
        assert_eq!(
            native, first,
            "the unknown second group is atomically neutralized"
        );
    } else {
        assert_eq!(
            native, expected,
            "Selected request must replay both native pairs verbatim, including every provider reference"
        );
        assert!(!blocks.iter().any(|block| block["text"]
            == "Historical search recorded; this history grants no current tool authority."));
    }
    let raw = requests[1]
        .raw_body
        .as_ref()
        .expect("raw transport capture");
    let (name, expected_bytes): (&str, &[u8]) = if control {
        (
            "selected_haiku_base.bytes",
            include_bytes!("selected_haiku_base.bytes"),
        )
    } else if placeholder {
        (
            "selected_placeholder_native_base.bytes",
            include_bytes!("selected_placeholder_native_base.bytes"),
        )
    } else {
        (
            "selected_sonnet_native_base.bytes",
            include_bytes!("selected_sonnet_native_base.bytes"),
        )
    };
    let manifest: Value =
        serde_json::from_str(include_str!("selected_native_base_oracles.json")).unwrap();
    assert_eq!(
        manifest["files"][name]["sha256"].as_str().unwrap(),
        xai_chat_state::persistence::native::digest(expected_bytes)
    );
    if control && scenario == ReplayScenario::Normal {
        assert!(
            mask_metadata_user_id(raw.as_bytes()) == mask_metadata_user_id(expected_bytes),
            "whole Haiku request differs from frozen base bytes"
        );
    } else if scenario == ReplayScenario::Normal {
        assert!(
            framed_native_bytes(raw.as_bytes()) == expected_bytes,
            "native blocks differ from frozen base bytes"
        );
    }
    if control {
        if let Some(output) = std::env::var_os("SELECTED_ORACLE_OUTPUT") {
            std::fs::write(output, raw.as_bytes()).unwrap();
        }
    }
    if scenario == ReplayScenario::ResumeAuxiliary {
        let reloaded = selected_flush_and_reload(&session).await;
        assert!(reloaded.identity == checkpoint.identity);
        for block in &checkpoint.source.ordered_blocks {
            assert!(reloaded.blobs[&block.block.digest] == checkpoint.blobs[&block.block.digest]);
        }
        if let Some(directory) = std::env::var_os("SELECTED_COMPAT_FIXED_OUTPUT") {
            selected_export_last_projection(&session, &std::path::PathBuf::from(directory));
        }
        server.enqueue_response(
            "/v1/messages",
            super::super::length_salvage_tests::messages_stop_sse("resumed replay complete"),
        );
        run_native_history_prompt(actor, "selected resume replay", "selected-resume-next")
            .await
            .unwrap();
        let resumed = server
            .requests()
            .into_iter()
            .filter(|request| request.path == "/v1/messages")
            .last()
            .unwrap();
        assert!(
            framed_native_bytes(resumed.raw_body.as_ref().unwrap().as_bytes())
                == include_bytes!("selected_sonnet_native_base.bytes")
        );
    }
    if matches!(
        scenario,
        ReplayScenario::Authority
            | ReplayScenario::CollisionBm25
            | ReplayScenario::CollisionPlaceholder
    ) {
        selected_handoff_authority(actor, &executions, collision).await;
    }
    if scenario == ReplayScenario::OldFNew {
        selected_old_f_and_new_group(&session, &server, &expected).await;
    }
    if matches!(
        scenario,
        ReplayScenario::N15Rewrite | ReplayScenario::N15PlaceholderRewrite
    ) {
        selected_n15_rewrite_and_reload(session, &server, &expected, expected_bytes).await;
    }
    raw.as_bytes().to_vec()
}

fn run(control: bool, placeholder: bool) {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::super::length_salvage_tests::block_on_session(move || {
            super::super::length_salvage_tests::current_thread_local(SYNTHETIC_SESSION.scope(
                (),
                async move {
                    replay(control, placeholder).await;
                },
            ));
        });
    });
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_sonnet_self_reference_replays_both_raw_pairs() {
    run(false, false);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_haiku_control_replays_both_raw_pairs() {
    run(true, false);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_placeholder_reference_replays_both_raw_pairs() {
    run(false, true);
}

fn native_byte_slices(bytes: &[u8]) -> Vec<&[u8]> {
    fn space(bytes: &[u8], at: &mut usize) {
        while bytes.get(*at).is_some_and(u8::is_ascii_whitespace) {
            *at += 1;
        }
    }
    fn string(bytes: &[u8], at: &mut usize) {
        assert_eq!(bytes[*at], b'"');
        *at += 1;
        loop {
            match bytes[*at] {
                b'\\' => *at += 2,
                b'"' => {
                    *at += 1;
                    break;
                }
                _ => *at += 1,
            }
        }
    }
    fn walk<'a>(bytes: &'a [u8], at: &mut usize, path: &mut Vec<String>, out: &mut Vec<&'a [u8]>) {
        space(bytes, at);
        let start = *at;
        match bytes[*at] {
            b'{' => {
                *at += 1;
                space(bytes, at);
                while bytes[*at] != b'}' {
                    let key_start = *at;
                    string(bytes, at);
                    let key: String = serde_json::from_slice(&bytes[key_start..*at]).unwrap();
                    space(bytes, at);
                    assert_eq!(bytes[*at], b':');
                    *at += 1;
                    path.push(key);
                    walk(bytes, at, path, out);
                    path.pop();
                    space(bytes, at);
                    if bytes[*at] != b',' {
                        break;
                    }
                    *at += 1;
                    space(bytes, at);
                }
                assert_eq!(bytes[*at], b'}');
                *at += 1;
            }
            b'[' => {
                *at += 1;
                space(bytes, at);
                let mut index = 0;
                while bytes[*at] != b']' {
                    path.push(index.to_string());
                    walk(bytes, at, path, out);
                    path.pop();
                    index += 1;
                    space(bytes, at);
                    if bytes[*at] != b',' {
                        break;
                    }
                    *at += 1;
                    space(bytes, at);
                }
                assert_eq!(bytes[*at], b']');
                *at += 1;
            }
            b'"' => string(bytes, at),
            _ => {
                while bytes
                    .get(*at)
                    .is_some_and(|b| !b.is_ascii_whitespace() && !b",]}".contains(b))
                {
                    *at += 1;
                }
            }
        }
        if path.len() == 4 && path[0] == "messages" && path[2] == "content" {
            let value: Value = serde_json::from_slice(&bytes[start..*at]).unwrap();
            if matches!(
                value["type"].as_str(),
                Some("server_tool_use" | "tool_search_tool_result")
            ) {
                out.push(&bytes[start..*at]);
            }
        }
    }
    serde_json::from_slice::<Value>(bytes).unwrap();
    let mut out = Vec::new();
    walk(bytes, &mut 0, &mut Vec::new(), &mut out);
    out
}

/// The whole-request Haiku oracle also carries `metadata.user_id`, a hash of the OS
/// user that built the request, so the frozen bytes only match on the generating
/// account. Replace that one string value with a fixed placeholder and leave every
/// other byte as captured. Bodies that are not JSON, or have no string
/// `metadata.user_id`, are returned unchanged.
fn mask_metadata_user_id(bytes: &[u8]) -> Vec<u8> {
    let user_id = serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|body| Some(body.get("metadata")?.get("user_id")?.as_str()?.to_owned()));
    let Some(user_id) = user_id else {
        return bytes.to_vec();
    };
    let needle = format!(r#""metadata":{{"user_id":"{user_id}""#).into_bytes();
    let masked = br#""metadata":{"user_id":"<masked-os-user>""#;
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some(at) = rest
        .windows(needle.len())
        .position(|window| window == needle.as_slice())
    {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(masked);
        rest = &rest[at + needle.len()..];
    }
    out.extend_from_slice(rest);
    out
}

fn framed_native_bytes(bytes: &[u8]) -> Vec<u8> {
    let blocks = native_byte_slices(bytes);
    let mut out = u32::try_from(blocks.len()).unwrap().to_be_bytes().to_vec();
    for block in blocks {
        out.extend(u64::try_from(block.len()).unwrap().to_be_bytes());
        out.extend(block);
    }
    out
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_native_scanner_preserves_lexical_slices() {
    let bytes = br#"{"other":{"type":"server_tool_use"},"messages":[{"content":[ {"type":"server_tool_use","input":{"nested":[{"text":"escaped \\\" { }"}]}} ,{"type":"text","text":"}"},{"type":"tool_search_tool_result","content":{"tool_references":[]}}]}]}"#;
    let blocks = native_byte_slices(bytes);
    assert_eq!(blocks.len(), 2);
    assert!(blocks[0].starts_with(br#"{"type":"server_tool_use""#));
    assert!(blocks[0].ends_with(b"}}"));
    assert_eq!(
        blocks[1],
        br#"{"type":"tool_search_tool_result","content":{"tool_references":[]}}"#
    );
    let framed = framed_native_bytes(bytes);
    assert_eq!(&framed[..4], &2_u32.to_be_bytes());
    assert_eq!(
        &framed[4..12],
        &u64::try_from(blocks[0].len()).unwrap().to_be_bytes()
    );
    assert_eq!(&framed[12..12 + blocks[0].len()], blocks[0]);
}

fn oracle_raw_encoder(placeholder: bool) -> Vec<u8> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{
        NativeReplayDialect, NativeReplayDomain,
    };
    let blocks = raw_pairs(false, placeholder);
    let mut items = vec![ConversationItem::user("selected fixture search")];
    items.extend(blocks.iter().map(|raw| ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw.clone()).unwrap(),
    }));
    items.push(ConversationItem::user("selected fixture replay"));
    let checkpoint = xai_chat_state::persistence::native::NativeCheckpoint::empty_projection_input(
        "selected-oracle".into(),
        &items,
    )
    .unwrap();
    let admission = xai_grok_sampling_types::SearchAdmission {
        supports_search_tool: true,
        has_searchable_tools: true,
    };
    let domain = NativeReplayDomain {
        backend: xai_grok_sampling_types::ApiBackend::Messages,
        dialect: NativeReplayDialect::Messages,
        model: "test".into(),
        row: "selected-fixture".into(),
        provider: "offline".into(),
        deployment: "synthetic".into(),
        deployment_revision: "1".into(),
        endpoint: "http://127.0.0.1/v1/messages".into(),
        principal: "synthetic".into(),
    };
    // Oracle-only Selected context. This does not exercise base preparation.
    let context = NativeHistoryRequestContext::captured(
        NativeHistoryRequirement::Selected,
        NativeHistoryCapture {
            history: checkpoint.record.history_boundary.clone(),
            history_revision: 1,
            lineage: checkpoint.record.lineage.clone(),
            native_generation: 1,
            high_water: 1,
            projection_revision: 0,
            strict_append_sequence: 1,
            binding_generation: 1,
            install_generation: 1,
            issued_request: "selected-oracle".into(),
            target: domain,
            execution: NativeHistoryExecution::Server,
            original_admission: admission,
            versions: NativeHistoryVersions {
                schema: 1,
                policy: 1,
                projection: 1,
                reader: 1,
                limits: 1,
            },
        },
        NativeHistoryWriteAuthority::SendOnly,
    );
    let request = ConversationRequest {
        items,
        model: Some("test".into()),
        max_output_tokens: Some(4096),
        search_admission: Some(admission),
        native_history: Some(
            xai_grok_sampling_types::request_validation::NativeHistoryRequest::new(context, None),
        ),
        ..Default::default()
    };
    let bytes =
        serde_json::to_vec(&xai_grok_sampling_types::build_messages_request(&request)).unwrap();
    assert_eq!(native_byte_slices(&bytes).len(), 4);
    framed_native_bytes(&bytes)
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_generate_base_oracles() {
    let Some(directory) = std::env::var_os("SELECTED_ORACLE_DIRECTORY") else {
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    let producer = std::env::var("SELECTED_ORACLE_PRODUCER").unwrap();
    assert_eq!(producer.len(), 40);
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::super::length_salvage_tests::block_on_session(move || {
            super::super::length_salvage_tests::current_thread_local(SYNTHETIC_SESSION.scope((), async move {
                let haiku = replay(true, false).await;
                assert!(haiku == replay(true, false).await, "whole-body oracle repeat changed");
                let sonnet = oracle_raw_encoder(false);
                let placeholder = oracle_raw_encoder(true);
                assert!(sonnet == oracle_raw_encoder(false));
                assert!(placeholder == oracle_raw_encoder(true));
                std::fs::create_dir_all(&directory).unwrap();
                let mut files = serde_json::Map::new();
                for (name, bytes) in [
                    ("selected_haiku_base.bytes", haiku),
                    ("selected_sonnet_native_base.bytes", sonnet),
                    ("selected_placeholder_native_base.bytes", placeholder),
                ] {
                    files.insert(name.into(), json!({"sha256":xai_chat_state::persistence::native::digest(&bytes),"byte_len":bytes.len()}));
                    std::fs::write(directory.join(name), bytes).unwrap();
                }
                let manifest = json!({
                    "producer_commit":producer,"framing_version":1,
                    "generator_test":"selected_generate_base_oracles",
                    "session_identity":"selected-public-fixture","model":"test",
                    "native_order":["srvtoolu_test_1KaEAu","srvtoolu_test_agyxxk","srvtoolu_test_1KaEAu","srvtoolu_test_agyxxk"],
                    "files":files,
                    "sonnet_placeholder_source":"raw encoder, oracle-only Selected context; not base preparation"
                });
                std::fs::write(directory.join("selected_native_base_oracles.json"), serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
            }));
        });
    });
}

fn run_scenario(scenario: ReplayScenario) {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::super::length_salvage_tests::block_on_session(move || {
            super::super::length_salvage_tests::current_thread_local(SYNTHETIC_SESSION.scope(
                (),
                REPLAY_SCENARIO.scope(scenario, async move {
                    replay(false, scenario == ReplayScenario::N15PlaceholderRewrite).await;
                }),
            ));
        });
    });
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_regex_self_reference_replays_both_raw_pairs() {
    run_scenario(ReplayScenario::Regex);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_undeclared_regex_atomically_demotes_second_group() {
    run_scenario(ReplayScenario::UndeclaredRegex);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_mixed_unknown_atomically_demotes_second_group() {
    run_scenario(ReplayScenario::MixedUnknown);
}

async fn selected_flush_and_reload(
    session: &NativeHistorySession,
) -> Arc<xai_chat_state::persistence::native::NativeCheckpoint> {
    use crate::session::storage::StorageAdapter;
    let (respond_to, ack) = tokio::sync::oneshot::channel();
    session
        .persistence
        .tx
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    tokio::time::timeout(NATIVE_TIMEOUT, ack)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let full = adapter
        .load_session(&session.actor.session_info)
        .await
        .unwrap();
    let light = adapter
        .load_session_without_updates(&session.actor.session_info)
        .await
        .unwrap();
    assert!(
        serde_json::to_value(&full.chat_history).unwrap()
            == serde_json::to_value(&light.chat_history).unwrap()
    );
    let checkpoint = adapter
        .read_native_history(&session.actor.session_info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    checkpoint.matches_history(&full.chat_history).unwrap();
    assert!(
        session
            .actor
            .chat_state_handle
            .reload_native_history_from_disk()
            .await
            .unwrap()
    );
    let live = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert!(
        live.source == checkpoint.source
            && live.identity == checkpoint.identity
            && live.bytes == checkpoint.bytes
    );
    checkpoint
}

async fn selected_auxiliary_keeps_inactive_policy(actor: &Arc<SessionActor>) {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    let before = actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let loaded_before = actor.chat_state_handle.read_native_loaded_authority().await;
    let setup = actor.prepare_side_call().await.unwrap();
    assert_eq!(
        setup.history_entry().requirement(),
        NativeHistoryRequirement::Inactive
    );
    let request = actor
        .side_call_request(
            &setup,
            actor.chat_state_handle.get_conversation().await,
            "selected-auxiliary".into(),
            "selected-auxiliary".into(),
        )
        .await;
    assert!(request.native_history.is_none() && request.native_bound_preparation.is_none());
    let (_, bytes) = setup
        .client
        .finalize_conversation_messages(&request)
        .unwrap();
    assert!(native_byte_slices(bytes.as_bytes()).is_empty());
    let body: Value = serde_json::from_slice(bytes.as_bytes()).unwrap();
    assert!(
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "tool_search_tool_bm25")
    );
    let after = actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert!(
        after.bytes == before.bytes
            && after.source == before.source
            && after.identity == before.identity
    );
    assert!(actor.chat_state_handle.read_native_loaded_authority().await == loaded_before);
}

async fn selected_retry_prompt(actor: &Arc<SessionActor>, clear_regex: bool) {
    use crate::session::acp_session::switch_projection::{
        NATIVE_HISTORY_BEFORE_FINALIZE, NativeHistoryBeforeFinalize, SITE3_MODE_PAIRS,
    };
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    let emissions = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Vec<String>>::new()));
    let mut prepare =
        |_: &mut ConversationRequest, _: &xai_chat_state::RequestTransportBinding| Ok(());
    SITE3_MODE_PAIRS.with(|pairs| pairs.borrow_mut().clear());
    actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("selected fixture replay"))
        .await;
    let slot = std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::from([
        NativeHistoryBeforeFinalize::AppendUser("synthetic pre-publication race"),
    ])));
    let mut salvage = super::super::length_salvage::LengthSalvage::new(None);
    let mut totals = Default::default();
    SELECTED_BOUND_DECLARATIONS
        .scope(
            emissions.clone(),
            SELECTED_CLEAR_REGEX_AFTER_FIRST_BUILD.scope(
                clear_regex,
                NATIVE_HISTORY_BEFORE_FINALIZE.scope(
                    slot,
                    actor.process_conversation_turn_for_native_history_test(
                        "selected-fixture-retry",
                        None,
                        None,
                        None,
                        &mut salvage,
                        &mut totals,
                        &mut prepare,
                    ),
                ),
            ),
        )
        .await
        .unwrap();
    actor
        .session_turn_active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    SITE3_MODE_PAIRS.with(|pairs| {
        let pairs = pairs.borrow();
        assert!(pairs.len() >= 2);
        assert!(pairs.iter().all(|pair| *pair
            == (
                NativeHistoryRequirement::Selected,
                NativeHistoryRequirement::Selected
            )));
    });
    let emissions = emissions.borrow();
    assert!(emissions.len() >= 2);
    if clear_regex {
        assert!(
            emissions
                .first()
                .unwrap()
                .iter()
                .any(|name| name == "tool_search_tool_regex")
        );
        assert!(
            !emissions
                .last()
                .unwrap()
                .iter()
                .any(|name| name == "tool_search_tool_regex")
        );
    } else {
        assert_eq!(emissions.first(), emissions.last());
    }
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_retry_reuses_mode_and_unchanged_declarations() {
    run_scenario(ReplayScenario::Retry);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_regex_retry_uses_fresh_bound_declarations() {
    run_scenario(ReplayScenario::RegexRetry);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_reload_and_auxiliary_preserve_request_local_authority() {
    run_scenario(ReplayScenario::ResumeAuxiliary);
}

fn selected_resume_with_latch(latch: Option<crate::session::persistence::NativeFormLatch>) {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
        Inactive, Selected,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::super::length_salvage_tests::block_on_session(move || {
            super::super::length_salvage_tests::current_thread_local(SYNTHETIC_SESSION.scope(
                (),
                async move {
                    let server = MockInferenceServer::start().await.unwrap();
                    server.set_capture_request_bytes(true);
                    server.enqueue_response("/v1/messages", response(&raw_pairs(false, false)));
                    let session = stale_history_session(&server).await;
                    selected_install_fixture_tools(&session.actor).await;
                    run_native_history_prompt(
                        &session.actor,
                        "selected fixture search",
                        "selected-latch-seed",
                    )
                    .await
                    .unwrap();
                    let checkpoint = selected_flush_and_reload(&session).await;
                    let seed = server.requests().into_iter().last().unwrap();
                    assert!(!seed.body.as_ref().unwrap()["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["name"] == "tool_search_tool_regex"));

                    let summary_path = session.directory.path().join("summary.json");
                    let mut summary: Value =
                        serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
                    match latch {
                        Some(saved) => {
                            summary["native_form_latch"] = serde_json::to_value(saved).unwrap();
                        }
                        None => {
                            summary.as_object_mut().unwrap().remove("native_form_latch");
                        }
                    }
                    std::fs::write(&summary_path, serde_json::to_vec_pretty(&summary).unwrap())
                        .unwrap();
                    let resumed = NativeHistorySession::resume(&server, session).await;
                    let actor = &resumed.actor;
                    selected_install_fixture_tools(actor).await;
                    kpu4_configure_messages_row(actor, &server, "test").await;
                    let restored = actor
                        .chat_state_handle
                        .read_native_history()
                        .await
                        .unwrap()
                        .checkpoint
                        .unwrap();
                    assert!(restored.source == checkpoint.source);
                    assert!(restored.identity == checkpoint.identity);
                    let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
                    sampling.server_tools = Some(vec!["tool_search_tool_regex_20251119".into()]);
                    actor.chat_state_handle.update_sampling_config(sampling);
                    server.enqueue_response(
                        "/v1/messages",
                        super::super::length_salvage_tests::messages_stop_sse("resumed replay"),
                    );
                    kpu3_reset_counts();
                    run_native_history_prompt(
                        actor,
                        "selected fixture replay",
                        "selected-latch-resume",
                    )
                    .await
                    .unwrap();
                    let request = server.requests().into_iter().last().unwrap();
                    let raw = request.raw_body.as_ref().expect("raw transport capture");
                    let body = request.body.as_ref().unwrap();
                    let declarations = body["tools"].as_array().unwrap();
                    assert!(declarations.iter().any(|tool| {
                        tool["name"] == "tool_search_tool_regex"
                            && tool["type"] == "tool_search_tool_regex_20251119"
                    }));
                    let mode = super::super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement));
                    if latch.is_some() {
                        assert_eq!(
                            mode,
                            Some(Selected),
                            "T14_RECORDED_CLEAR: restored clear latch must retain Selected"
                        );
                        for name in ["tool_search_tool_bm25", "DeferredToolPlaceholder"] {
                            assert!(declarations.iter().any(|tool| tool["name"] == name));
                        }
                        assert!(
                            framed_native_bytes(raw.as_bytes())
                                == include_bytes!("selected_sonnet_native_base.bytes"),
                            "T14_RECORDED_CLEAR_RAW: both non-F self-reference groups remain raw"
                        );
                    } else {
                        assert_eq!(
                            mode,
                            Some(Inactive),
                            "T14_LEGACY_INACTIVE: discovery without a recorded latch resumes conservatively"
                        );
                        assert!(
                            native_byte_slices(raw.as_bytes()).is_empty(),
                            "T14_LEGACY_D2: conservative resume must not replay Selected raw blocks"
                        );
                    }
                },
            ));
        });
    });
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_self_reference_t14_recorded_clear_latch_rebinds_raw_groups() {
    selected_resume_with_latch(Some(crate::session::persistence::NativeFormLatch::default()));
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_self_reference_t14_legacy_resume_without_latch_stays_inactive() {
    selected_resume_with_latch(None);
}

fn selected_bundle_normalized(
    checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
) -> Value {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let (links, accounting) = match &checkpoint.identity {
        NativeIdentityExtension::Revision1Unknown => (json!(null), json!(null)),
        NativeIdentityExtension::Revision2 {
            eligible_member_links,
            eligible_member_accounting,
        } => (
            json!(eligible_member_links),
            json!(eligible_member_accounting),
        ),
    };
    let messages = match &checkpoint.messages_metadata {
        NativeMessagesMetadataState::LegacyUnrecorded => json!(null),
        NativeMessagesMetadataState::Revision3 {
            messages_response_metadata,
        } => json!(messages_response_metadata),
    };
    json!({"record":checkpoint.record,"source":checkpoint.source,"active":checkpoint.active,"ledger":checkpoint.ledger,
        "eligible_links":links,"eligible_accounting":accounting,"messages_metadata":messages})
}

fn selected_export_last_projection(session: &NativeHistorySession, directory: &std::path::Path) {
    use xai_chat_state::persistence::native::{
        NativeCheckpoint, NativeCompoundProofInput, digest, strict_history_jsonl,
    };
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let native = session.directory.path().join("native_history");
    let (commit, authority): (NativeCompoundCommit, Vec<u8>) =
        std::fs::read_dir(native.join("blobs"))
            .unwrap()
            .filter_map(|entry| {
                let bytes = std::fs::read(entry.ok()?.path()).ok()?;
                let commit: NativeCompoundCommit = serde_json::from_slice(&bytes).ok()?;
                (commit.operation == NativeCompoundOperation::Projection).then_some((commit, bytes))
            })
            .max_by_key(|(commit, _)| commit.high_water)
            .expect("fixed writer published a projection");
    let load = |reference: &NativeBlobRef| {
        let path = if reference.kind == "ordinary_history_jsonl" {
            native
                .join("history")
                .join(format!("{}.jsonl", reference.digest))
        } else {
            native
                .join("blobs")
                .join(format!("{}.json", reference.digest))
        };
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(digest(&bytes), reference.digest);
        assert_eq!(bytes.len() as u64, reference.byte_len);
        bytes
    };
    assert!(
        std::fs::read(
            native
                .join("blobs")
                .join(format!("{}.json", digest(&authority)))
        )
        .unwrap()
            == authority
    );
    let metadata = load(commit.projection.as_ref().unwrap());
    let image = load(&commit.after_image.as_ref().unwrap().blob);
    let checkpoint_bytes = load(&commit.checkpoint);
    let checkpoint = NativeCheckpoint::decode_with_compound_proof(
        checkpoint_bytes.clone(),
        NativeCompoundProofInput {
            commit: commit.clone(),
            authority_bytes: authority.clone().into(),
            metadata_bytes: metadata.clone().into(),
            image_bytes: image.clone().into(),
        },
        |reference| Ok(load(reference)),
    )
    .unwrap();
    checkpoint.validate().unwrap();
    assert!(
        checkpoint
            .active
            .dispositions
            .values()
            .all(|value| value == "KEEP")
    );
    let NativeIdentityExtension::Revision2 {
        eligible_member_links,
        ..
    } = &checkpoint.identity
    else {
        unreachable!()
    };
    assert!(eligible_member_links.iter().any(|link| matches!(
        link.identity,
        NativeEligibleMemberIdentity::Unavailable {
            reason: NativeUnavailable::UnknownIdentity
        }
    )));
    let history = strict_history_jsonl(&image).unwrap();
    checkpoint.matches_history(&history).unwrap();
    std::fs::create_dir_all(directory.join("blobs")).unwrap();
    std::fs::create_dir_all(directory.join("compound")).unwrap();
    let mut files = std::collections::BTreeMap::new();
    for (name, bytes) in [
        ("checkpoint.json".into(), checkpoint_bytes),
        ("history.json".into(), serde_json::to_vec(&history).unwrap()),
        (
            "expected.json".into(),
            serde_json::to_vec(&selected_bundle_normalized(&checkpoint)).unwrap(),
        ),
        ("compound/commit.json".into(), authority.clone()),
        ("compound/authority.bytes".into(), authority),
        ("compound/metadata.bytes".into(), metadata),
        ("compound/image.jsonl".into(), image),
    ]
    .into_iter()
    .chain(
        checkpoint
            .blobs
            .iter()
            .map(|(digest, bytes)| (format!("blobs/{digest}"), bytes.to_vec())),
    ) {
        files.insert(name.clone(), digest(&bytes));
        std::fs::write(directory.join(name), bytes).unwrap();
    }
    let manifest = json!({"case":"fixed-keep","profile":3,"producer_commit":std::env::var("SELECTED_FIXED_PRODUCER").unwrap(),
        "producer_tree":std::env::var("SELECTED_FIXED_TREE").unwrap(),"files":files});
    std::fs::write(
        directory.join("case.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[derive(Debug, Clone)]
struct SelectedClientTool {
    name: &'static str,
    executions: Arc<std::sync::atomic::AtomicUsize>,
}
impl xai_grok_tools::types::tool_metadata::ToolMetadata for SelectedClientTool {
    xai_grok_tools::tool_contract! {
        input_schema: Self,
        llm_input_schema: Remote,
        side_effects: Unknown,
        replay_policy: Never,
        turn_scope: Owned,
        concurrency: WriteExclusive,
        surface_policy: Dynamic,
    }

    fn kind(&self) -> xai_grok_tools::types::tool::ToolKind {
        xai_grok_tools::types::tool::ToolKind::Other
    }
    fn tool_namespace(&self) -> xai_grok_tools::types::tool::ToolNamespace {
        xai_grok_tools::types::tool::ToolNamespace::GrokBuild
    }
    fn description_template(&self) -> &str {
        "Synthetic collision client"
    }
}
impl xai_tool_runtime::Tool for SelectedClientTool {
    type Args = Value;
    type Output = xai_grok_tools::types::output::ToolOutput;
    fn id(&self) -> xai_tool_protocol::ToolId {
        xai_tool_protocol::ToolId::new(self.name).unwrap()
    }
    fn description(
        &self,
        _: &xai_tool_runtime::ListToolsContext,
    ) -> xai_tool_types::ToolDescription {
        xai_tool_types::ToolDescription::new(self.name, "Synthetic collision client")
    }
    async fn run(
        &self,
        _: xai_tool_runtime::ToolCallContext,
        _: Value,
    ) -> Result<Self::Output, xai_tool_runtime::ToolError> {
        self.executions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(xai_grok_tools::types::output::ToolOutput::Text(
            "synthetic client result".into(),
        ))
    }
}

async fn selected_handoff_authority(
    actor: &Arc<SessionActor>,
    executions: &Arc<std::sync::atomic::AtomicUsize>,
    collision: Option<&str>,
) {
    use xai_grok_sampling_types::{ToolCallFunction, ToolCallResponse};
    let loaded = actor
        .chat_state_handle
        .read_native_loaded_authority()
        .await
        .unwrap();
    for name in [
        "tool_search_tool_bm25",
        "tool_search_tool_regex",
        "DeferredToolPlaceholder",
    ] {
        assert_eq!(
            loaded
                .definitions
                .iter()
                .any(|definition| definition.invocation_name == name),
            collision == Some(name)
        );
    }
    assert!(
        actor
            .chat_state_handle
            .seed_native_waiting_client("selected-client-handoff")
            .await
    );
    for name in [
        "tool_search_tool_bm25",
        "tool_search_tool_regex",
        "DeferredToolPlaceholder",
    ] {
        if collision == Some(name) {
            continue;
        }
        let error = actor
            .execute_tool_calls_with_native_recovery(
                vec![ToolCallResponse {
                    id: "selected-client-handoff".into(),
                    kind: "function".into(),
                    function: ToolCallFunction::new(name, "{}"),
                }],
                None,
                None,
            )
            .await
            .expect_err("declaration-only name must not dispatch");
        assert_eq!(
            crate::sampling::error::error_code_from_data(&error),
            Some("native_bound_tool_unavailable")
        );
    }
    assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);
    let ordinary = collision.unwrap_or("fleet__storage_volume_size");
    assert!(
        loaded
            .definitions
            .iter()
            .any(|definition| definition.invocation_name == ordinary)
    );
    let bridge = actor.agent.borrow().tool_bridge().clone();
    bridge
        .call(ordinary, json!({}), "selected-ordinary-control")
        .await
        .unwrap();
    assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_declarations_never_register_executable_clients() {
    run_scenario(ReplayScenario::Authority);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_bm25_collision_remains_a_loaded_callable_client() {
    run_scenario(ReplayScenario::CollisionBm25);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_placeholder_collision_remains_a_loaded_callable_client() {
    run_scenario(ReplayScenario::CollisionPlaceholder);
}

fn captured_native_values(server: &MockInferenceServer) -> Vec<Value> {
    let request = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/v1/messages")
        .last()
        .unwrap();
    native_byte_slices(request.raw_body.as_ref().unwrap().as_bytes())
        .into_iter()
        .map(|bytes| serde_json::from_slice(bytes).unwrap())
        .collect()
}

async fn selected_old_f_and_new_group(
    session: &NativeHistorySession,
    server: &MockInferenceServer,
    original: &[Value],
) {
    use xai_grok_sampling_types::conversation::native_search_history::{
        NativeEligibleMemberIdentity, NativeIdentityExtension, NativeUnavailable,
    };
    let actor = &session.actor;
    let persisted = selected_flush_and_reload(session).await;
    let old = persisted
        .ledger
        .groups
        .iter()
        .find(|group| group.validated_join.as_deref() == original[1]["id"].as_str())
        .unwrap();
    assert_eq!(persisted.active.dispositions[&old.key], "F");
    let result = persisted
        .source
        .ordered_blocks
        .iter()
        .find(|block| {
            let raw: Value = serde_json::from_slice(&persisted.blobs[&block.block.digest]).unwrap();
            raw == original[3]
        })
        .unwrap();
    let mut reference = result.coordinates.clone();
    reference.submember = Some(3);
    let NativeIdentityExtension::Revision2 {
        eligible_member_links,
        ..
    } = &persisted.identity
    else {
        unreachable!()
    };
    let old_link = eligible_member_links
        .iter()
        .find(|link| link.source == reference)
        .unwrap()
        .clone();
    assert_eq!(
        old_link.identity,
        NativeEligibleMemberIdentity::Unavailable {
            reason: NativeUnavailable::UnknownIdentity
        }
    );
    let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
    sampling.server_tools = Some(vec!["tool_search_tool_regex_20251119".into()]);
    actor.chat_state_handle.update_sampling_config(sampling);
    let mut fresh = vec![original[1].clone(), original[3].clone()];
    fresh[0]["id"] = json!("srvtoolu_fresh_eligible");
    fresh[1]["tool_use_id"] = json!("srvtoolu_fresh_eligible");
    server.enqueue_response("/v1/messages", response(&fresh));
    run_native_history_prompt(
        actor,
        "capture new eligible group",
        "selected-fresh-capture",
    )
    .await
    .unwrap();
    server.enqueue_response(
        "/v1/messages",
        super::super::length_salvage_tests::messages_stop_sse("new group replay complete"),
    );
    run_native_history_prompt(actor, "replay new eligible group", "selected-fresh-replay")
        .await
        .unwrap();
    let expected = vec![
        original[0].clone(),
        original[2].clone(),
        fresh[0].clone(),
        fresh[1].clone(),
    ];
    assert_eq!(captured_native_values(server), expected);
    let checkpoint = selected_flush_and_reload(session).await;
    let old = checkpoint
        .ledger
        .groups
        .iter()
        .find(|group| group.validated_join.as_deref() == original[1]["id"].as_str())
        .unwrap();
    assert_eq!(checkpoint.active.dispositions[&old.key], "F");
    let new = checkpoint
        .ledger
        .groups
        .iter()
        .find(|group| group.validated_join.as_deref() == Some("srvtoolu_fresh_eligible"))
        .unwrap();
    assert_eq!(checkpoint.active.dispositions[&new.key], "KEEP");
    let NativeIdentityExtension::Revision2 {
        eligible_member_links,
        ..
    } = &checkpoint.identity
    else {
        unreachable!()
    };
    assert_eq!(
        eligible_member_links
            .iter()
            .find(|link| link.source == reference),
        Some(&old_link)
    );
    for block in &persisted.source.ordered_blocks {
        assert_eq!(
            checkpoint.blobs[&block.block.digest],
            persisted.blobs[&block.block.digest]
        );
    }
    let retained: Vec<Value> = checkpoint
        .source
        .ordered_blocks
        .iter()
        .filter_map(|block| {
            let raw: Value =
                serde_json::from_slice(&checkpoint.blobs[&block.block.digest]).unwrap();
            (raw["id"] == original[1]["id"] || raw["tool_use_id"] == original[1]["id"])
                .then_some(raw)
        })
        .collect();
    assert_eq!(retained, vec![original[1].clone(), original[3].clone()]);
    server.enqueue_response(
        "/v1/messages",
        super::super::length_salvage_tests::messages_stop_sse("reloaded new group complete"),
    );
    run_native_history_prompt(
        actor,
        "reloaded new eligible group",
        "selected-fresh-resume",
    )
    .await
    .unwrap();
    assert_eq!(captured_native_values(server), expected);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_persisted_f_never_revives_while_new_eligible_group_replays() {
    run_scenario(ReplayScenario::OldFNew);
}

async fn selected_n15_rewrite_and_reload(
    session: NativeHistorySession,
    server: &MockInferenceServer,
    expected: &[Value],
    expected_bytes: &[u8],
) {
    use xai_grok_sampling_types::conversation::native_search_history::{
        NativeEligibleMemberIdentity, NativeIdentityExtension, NativeUnavailable,
    };
    let actor = &session.actor;
    let kept = selected_flush_and_reload(&session).await;
    assert!(
        kept.active
            .dispositions
            .values()
            .all(|value| value == "KEEP")
    );
    let result = kept
        .source
        .ordered_blocks
        .iter()
        .find(|block| {
            serde_json::from_slice::<Value>(&kept.blobs[&block.block.digest]).unwrap()
                == expected[3]
        })
        .unwrap();
    let mut reference = result.coordinates.clone();
    reference.submember = Some(3);
    let NativeIdentityExtension::Revision2 {
        eligible_member_links,
        ..
    } = &kept.identity
    else {
        unreachable!()
    };
    let link = eligible_member_links
        .iter()
        .find(|link| link.source == reference)
        .unwrap();
    assert_eq!(
        link.identity,
        NativeEligibleMemberIdentity::Unavailable {
            reason: NativeUnavailable::UnknownIdentity
        }
    );
    let before = actor.chat_state_handle.get_conversation().await;
    let mut compacted = before.clone();
    let prefix = compacted
        .iter()
        .position(|item| matches!(item, ConversationItem::User(_)))
        .unwrap();
    compacted[prefix] = ConversationItem::user("selected compacted prefix summary");
    assert_ne!(
        xai_chat_state::persistence::native::history_jsonl(&before).unwrap(),
        xai_chat_state::persistence::native::history_jsonl(&compacted).unwrap()
    );
    actor
        .chat_state_handle
        .replace_conversation_for_compaction(compacted.clone());
    let _ = actor.chat_state_handle.get_conversation().await;
    let rewritten = selected_flush_and_reload(&session).await;
    assert!(rewritten.rewrite_proof.is_some());
    assert!(rewritten.compound_proof.is_none());
    assert!(rewritten.record.generation > kept.record.generation);
    assert_eq!(rewritten.source, kept.source);
    assert_eq!(rewritten.identity, kept.identity);
    assert_eq!(rewritten.active.dispositions, kept.active.dispositions);
    assert_eq!(
        xai_chat_state::persistence::native::history_jsonl(
            &actor.chat_state_handle.get_conversation().await
        )
        .unwrap(),
        xai_chat_state::persistence::native::history_jsonl(&compacted).unwrap()
    );
    for block in &kept.source.ordered_blocks {
        assert_eq!(
            rewritten.blobs[&block.block.digest],
            kept.blobs[&block.block.digest]
        );
    }
    let session = NativeHistorySession::resume(server, session).await;
    let actor = &session.actor;
    let executions = selected_install_fixture_tools(actor).await;
    let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
    sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    sampling.supports_search_tool = true;
    actor.chat_state_handle.update_sampling_config(sampling);
    let mut entry = super::super::support::entry_with_search_flag("test", true);
    entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    entry.api_base_url = Some(server.url());
    entry.api_key = Some("test-key".into());
    actor.models_manager.insert_test_entry("test", entry);
    assert_eq!(
        xai_chat_state::persistence::native::history_jsonl(
            &actor.chat_state_handle.get_conversation().await
        )
        .unwrap(),
        xai_chat_state::persistence::native::history_jsonl(&compacted).unwrap()
    );
    assert_eq!(
        actor.current_row_native_history().await,
        xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected
    );
    server.enqueue_response(
        "/v1/messages",
        super::super::length_salvage_tests::messages_stop_sse("rewritten replay complete"),
    );
    run_native_history_prompt(
        actor,
        "selected rewritten replay",
        "selected-rewritten-next",
    )
    .await
    .unwrap();
    assert_eq!(captured_native_values(server), expected);
    let request = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/v1/messages")
        .last()
        .unwrap();
    assert_eq!(
        framed_native_bytes(request.raw_body.as_ref().unwrap().as_bytes()),
        expected_bytes
    );
    let prepared = selected_flush_and_reload(&session).await;
    assert!(prepared.rewrite_proof.is_none());
    assert!(prepared.compound_proof.is_some());
    assert_eq!(prepared.identity, kept.identity);
    assert_eq!(prepared.active.dispositions, kept.active.dispositions);
    selected_handoff_authority(actor, &executions, None).await;
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_kept_self_reference_survives_n15_rewrite_and_reload() {
    run_scenario(ReplayScenario::N15Rewrite);
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_placeholder_survives_n15_session_resume_without_authority() {
    run_scenario(ReplayScenario::N15PlaceholderRewrite);
}

fn selected_wire_control_bodies() -> std::collections::BTreeMap<String, String> {
    use xai_grok_sampling_types::{ToolExposure, ToolSpec};
    let deferred = FIXTURE["request_tools"]["deferred_fixture_names"]
        .as_array()
        .unwrap();
    let immediate = FIXTURE["request_tools"]["immediate_names"]
        .as_array()
        .unwrap();
    let tools: Vec<_> = immediate
        .iter()
        .chain(deferred)
        .map(|name| ToolSpec {
            namespace: None,
            name: name.as_str().unwrap().into(),
            description: Some("Synthetic wire control".into()),
            parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
            exposure: if deferred.contains(name) {
                ToolExposure::Deferred
            } else {
                ToolExposure::default()
            },
        })
        .collect();
    let mut items = vec![ConversationItem::user("synthetic wire control")];
    items.extend(
        raw_pairs(false, false)
            .into_iter()
            .map(|raw| ConversationItem::Discovery {
                item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(raw).unwrap(),
            }),
    );
    items.push(ConversationItem::user("synthetic continuation"));
    let mut request = ConversationRequest {
        items,
        model: Some("test".into()),
        max_output_tokens: Some(4096),
        search_admission: Some(xai_grok_sampling_types::SearchAdmission::for_row(
            true, &tools,
        )),
        tools,
        ..Default::default()
    };
    let config = xai_grok_sampler::SamplerConfig {
        model: "test".into(),
        base_url: "http://127.0.0.1".into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_completion_tokens: Some(4096),
        ..Default::default()
    };
    let messages = xai_grok_sampler::SamplingClient::new(config.clone()).unwrap();
    let (_, inactive) = messages.finalize_conversation_messages(&request).unwrap();
    assert!(native_byte_slices(inactive.as_bytes()).is_empty());
    let call = json!({"type":"tool_search_call","id":"response_control_call","call_id":"response-control","execution":"client","status":"completed","arguments":{"query":"synthetic"}});
    request.items = vec![
        ConversationItem::user("synthetic response control"),
        ConversationItem::Discovery {
            item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(call).unwrap(),
        },
        ConversationItem::Discovery {
            item: xai_grok_sampling_types::tool_search::ToolSearchItem::client_answer(
                "response-control",
                vec![
                    json!({"type":"function","name":"tool_search_tool_bm25","parameters":{"type":"object","properties":{}}}),
                    json!({"type":"function","name":"DeferredToolPlaceholder","parameters":{"type":"object","properties":{}}}),
                ],
            ),
        },
        ConversationItem::user("synthetic response continuation"),
    ];
    let responses = xai_grok_sampler::SamplingClient::new(xai_grok_sampler::SamplerConfig {
        api_backend: xai_grok_sampler::ApiBackend::Responses,
        ..config
    })
    .unwrap();
    let (_, response) = responses.finalize_conversation_messages(&request).unwrap();
    std::collections::BTreeMap::from([
        (
            "inactive_messages".into(),
            std::str::from_utf8(inactive.as_bytes()).unwrap().to_owned(),
        ),
        (
            "responses".into(),
            std::str::from_utf8(response.as_bytes()).unwrap().to_owned(),
        ),
    ])
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_generate_rebased_wire_controls() {
    let Some(output) = std::env::var_os("SELECTED_WIRE_CONTROL_OUTPUT") else {
        return;
    };
    let first = selected_wire_control_bodies();
    assert!(
        first == selected_wire_control_bodies(),
        "wire control must repeat exactly"
    );
    let controls: serde_json::Map<String,Value> = first.into_iter().map(|(name,bytes)| {
        (name,json!({"sha256":xai_chat_state::persistence::native::digest(bytes.as_bytes()),"bytes":bytes}))
    }).collect();
    std::fs::write(output,serde_json::to_vec_pretty(&json!({"producer_commit":std::env::var("SELECTED_FIXED_PRODUCER").unwrap(),"controls":controls})).unwrap()).unwrap();
}

#[test]
#[serial_test::serial(selected_self_reference)]
fn selected_inactive_and_responses_bytes_match_rebased_base() {
    let manifest: Value =
        serde_json::from_str(include_str!("selected_native_base_oracles.json")).unwrap();
    for (name, bytes) in selected_wire_control_bodies() {
        let expected = manifest["controls"][&name]["bytes"].as_str().unwrap();
        assert_eq!(
            manifest["controls"][&name]["sha256"].as_str().unwrap(),
            xai_chat_state::persistence::native::digest(expected.as_bytes())
        );
        assert!(
            bytes.as_bytes() == expected.as_bytes(),
            "unchanged wire control differs: {name}"
        );
    }
}
