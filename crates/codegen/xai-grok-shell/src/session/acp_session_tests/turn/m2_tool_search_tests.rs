//! M2 tool search on Messages shell acceptance tests (#3, #5, #7, #8, #9, #25, #29 shell aborts).

use super::rate_limit_backoff_tests::{SessionKind, actor_under_test, pump_local_tasks};
use super::support::test_agent_with_tools;
use super::*;
use std::sync::Arc;
use std::time::Duration;
use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
use xai_grok_sampling_types::conversation::tool_search::{ToolSearchItem, ToolSearchKind};
use xai_grok_sampling_types::{ApiBackend, ConversationItem, ToolExposure, ToolSearchMode};
use xai_grok_test_support::{MockInferenceServer, ScriptedResponse, SseEvent};
use xai_grok_tools::implementations::grok_build::todo::TodoWriteTool;
use xai_grok_tools::implementations::search_tool::{SEARCH_TOOL_NAME, SearchTool};
use xai_grok_tools::implementations::use_tool::UseTool;
use xai_grok_tools::registry::types::ToolConfig;
use xai_grok_tools::types::tool_index::ToolSearchIndex;

fn messages_sse_response(blocks: Vec<serde_json::Value>, stop_reason: &str) -> ScriptedResponse {
    let mut events = vec![serde_json::json!({
        "type": "message_start",
        "message": {
            "id": "msg_m2_test",
            "type": "message",
            "role": "assistant",
            "content": [],
            "model": "claude-m2-test",
            "stop_reason": null,
            "usage": {
                "input_tokens": 10,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0
            }
        }
    })];
    for (idx, block) in blocks.into_iter().enumerate() {
        events.push(serde_json::json!({
            "type": "content_block_start",
            "index": idx,
            "content_block": block,
        }));
        events.push(serde_json::json!({
            "type": "content_block_stop",
            "index": idx,
        }));
    }
    events.push(serde_json::json!({
        "type": "message_delta",
        "delta": { "stop_reason": stop_reason },
        "usage": { "output_tokens": 12, "input_tokens": 10 }
    }));
    events.push(serde_json::json!({ "type": "message_stop" }));
    ScriptedResponse::sse(
        events
            .into_iter()
            .map(|e| SseEvent::data(e.to_string()))
            .collect(),
    )
}

fn seed_m2_mcp_snapshot(actor: &SessionActor) {
    use crate::session::tool_index::{ServerMetadata, ToolMetadata};
    let mut snapshot = actor.tool_metadata_snapshot.lock().unwrap();
    snapshot.tools = vec![
        ToolMetadata {
            qualified_name: "shipping__lookup_eta".to_string(),
            server_name: "shipping".to_string(),
            tool_name: "lookup_eta".to_string(),
            description: "Look up shipping ETA by order ID".to_string(),
            parameters: vec!["order_id".to_string()],
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "order_id": { "type": "string" } },
                "required": ["order_id"]
            }),
        },
        ToolMetadata {
            qualified_name: "billing__get_invoice".to_string(),
            server_name: "billing".to_string(),
            tool_name: "get_invoice".to_string(),
            description: "Retrieve billing invoice".to_string(),
            parameters: vec!["invoice_id".to_string()],
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "invoice_id": { "type": "string" } }
            }),
        },
    ];
    snapshot.servers = vec![
        ServerMetadata {
            name: "shipping".to_string(),
            description: Some("Shipping tools".to_string()),
        },
        ServerMetadata {
            name: "billing".to_string(),
            description: Some("Billing tools".to_string()),
        },
    ];
    snapshot.mcp_initialized = true;
}

async fn install_m2_tools(actor: &SessionActor) {
    let agent = test_agent_with_tools(vec![
        ToolConfig::for_tool::<TodoWriteTool>(),
        ToolConfig::for_tool::<SearchTool>(),
        ToolConfig::for_tool::<UseTool>(),
    ])
    .await;
    *actor.agent.borrow_mut() = agent;
    actor
        .workspace_ops
        .bind_local_session(
            &actor.session_id_string(),
            actor.tool_context.cwd.as_path().to_path_buf(),
            actor.tool_context.hunk_tracker_handle.clone(),
            actor.agent.borrow().tool_bridge().toolset(),
            None,
        )
        .expect("bind m2 test tools");
}

async fn configure_m2_messages_actor(
    server: &MockInferenceServer,
    tool_search: ToolSearchMode,
) -> Arc<SessionActor> {
    let retry_policy = xai_grok_sampler::RetryPolicy {
        max_retries: 0,
        ..Default::default()
    };
    let (actor, _retries) =
        actor_under_test(server, SessionKind::Main, retry_policy, false).await;
    install_m2_tools(&actor).await;
    seed_m2_mcp_snapshot(&actor);

    let mut entry = crate::agent::config::ModelEntry::fallback(
        "claude-m2-test",
        &crate::agent::config::EndpointsConfig::default(),
    );
    entry.info.api_backend = ApiBackend::Messages;
    entry.info.supports_search_tool = tool_search.legacy_admission_bit(ApiBackend::Messages);
    entry.info.tool_search = tool_search;
    entry.api_base_url = Some(server.url());
    entry.api_key = Some("test-key".to_string());
    actor
        .models_manager
        .insert_test_entry("claude-m2-test", entry);
    actor
        .models_manager
        .set_current_model_id(acp::ModelId::new("claude-m2-test"));

    let mut cfg = actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .expect("sampling config");
    cfg.base_url = server.url();
    cfg.api_backend = ApiBackend::Messages;
    cfg.model = "claude-m2-test".to_string();
    cfg.supports_search_tool = tool_search.legacy_admission_bit(ApiBackend::Messages);
    cfg.tool_search = tool_search;
    actor.chat_state_handle.update_sampling_config(cfg);
    actor
}

/// Acceptance #25 (Q4): carrier name in sampling-types equals `SEARCH_TOOL_NAME` in tools.
#[test]
fn carrier_name_matches_search_tool_name() {
    assert_eq!(
        xai_grok_sampling_types::TOOL_SEARCH_CARRIER_NAME,
        SEARCH_TOOL_NAME
    );
}

/// Acceptance #7 (C3 / F8): `select:` grammar works in `Bm25ToolSearchIndex::search_snapshot`,
/// drops unknown names, returns zero hits when nothing selected, and yields identical results
/// through both `search_tool` (M1) and `tool_search_results` (M2 answer arm).
#[tokio::test(flavor = "current_thread")]
async fn select_grammar_shared_backing() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;

            let index = crate::session::tool_index::Bm25ToolSearchIndex::new(
                actor.tool_metadata_snapshot.clone(),
            );
            // Exact select with trimming + unknown name dropped.
            let snap = index.search_snapshot(
                "select: shipping__lookup_eta , nonexistent_tool , billing__get_invoice ",
                10,
            );
            let names: Vec<&str> = snap.results.iter().map(|r| r.tool_name.as_str()).collect();
            assert_eq!(
                names,
                vec!["shipping__lookup_eta", "billing__get_invoice"],
                "select: must return exact trimmed matches and drop unknowns"
            );

            // Empty / all-unknown select returns zero hits (C4).
            let empty = index.search_snapshot("select:no_such_tool,also_missing", 10);
            assert!(empty.results.is_empty(), "unknown-only select must be zero hits");
            let blank = index.search_snapshot("select:   ", 10);
            assert!(blank.results.is_empty(), "blank select must be zero hits");
            let zero_limit = index.search_snapshot("select:shipping__lookup_eta", 0);
            assert!(
                zero_limit.results.is_empty(),
                "limit == 0 must return zero hits"
            );

            // Shared backing (C3): `tool_search_results` (M2 answer arm) returns identical hits.
            let m2_hits = actor.tool_search_results(
                "select:shipping__lookup_eta,unknown,billing__get_invoice",
                10,
            );
            let m2_names: Vec<&str> = m2_hits.iter().map(|r| r.tool_name.as_str()).collect();
            assert_eq!(m2_names, names, "M1 search_snapshot and M2 tool_search_results agree");

            // Exercise the exact `ToolIndex` trait object backing `SearchTool` (M1 path).
            let m1_index = xai_grok_tools::types::tool_index::ToolIndex(Arc::new(index));
            let m1_snap = m1_index.0.search_snapshot(
                "select:shipping__lookup_eta,unknown,billing__get_invoice",
                10,
            );
            let m1_names: Vec<&str> = m1_snap.results.iter().map(|t| t.tool_name.as_str()).collect();
            assert_eq!(m1_names, m2_names, "SearchTool M1 and tool_search_results M2 agree");
        })
        .await;
}

/// Acceptance #3 (C1): `pause_turn`, sampling error, and media over-cap resample leave NO
/// Discovery Call in history.
#[tokio::test(flavor = "current_thread")]
async fn m2_uncommitted_stream_mints_no_call() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // Case 1: pause_turn carrying a search_tool tool_use -> no Discovery Call in history.
            {
                let server = MockInferenceServer::start().await.expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    messages_sse_response(
                        vec![serde_json::json!({
                            "type": "tool_use",
                            "id": "toolu_pause_1",
                            "name": SEARCH_TOOL_NAME,
                            "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                        })],
                        "pause_turn",
                    ),
                );
                let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user("pause case"));
                let res = actor
                    .process_conversation_turn_with_recovery(
                        "req-m2-pause",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    )
                    .await;
                assert!(res.is_err(), "pause_turn must fail without commit");
                let conv = actor.chat_state_handle.get_conversation().await;
                assert!(
                    conv.iter().all(|item| item.discovery().is_none()),
                    "pause_turn must mint no Discovery Call: {conv:#?}"
                );

            }

            // Case 2: HTTP 500 error -> no Discovery Call in history.
            {
                let server = MockInferenceServer::start().await.expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    ScriptedResponse::text(500, "internal error"),
                );
                let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user("error case"));
                let res = actor
                    .process_conversation_turn_with_recovery(
                        "req-m2-err",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    )
                    .await;
                assert!(res.is_err(), "HTTP 500 must fail");
                let conv = actor.chat_state_handle.get_conversation().await;
                assert!(
                    conv.iter().all(|item| item.discovery().is_none()),
                    "error must mint no Discovery Call: {conv:#?}"
                );

            }

            // Case 3: media over-cap resample (search_tool + egregious media calls, then clean text)
            // -> the resampled turn is discarded before commit and mints NO Discovery Call.
            {
                let server = MockInferenceServer::start().await.expect("mock server");
                let mut overcap_blocks = vec![serde_json::json!({
                    "type": "tool_use",
                    "id": "toolu_overcap_search",
                    "name": SEARCH_TOOL_NAME,
                    "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                })];
                // 2x over default max (8 images -> 16 is egregious).
                for i in 0..16 {
                    overcap_blocks.push(serde_json::json!({
                        "type": "tool_use",
                        "id": format!("toolu_img_{i}"),
                        "name": "image_gen",
                        "input": { "prompt": format!("cat {i}") }
                    }));
                }
                server.enqueue_response(
                    "/v1/messages",
                    messages_sse_response(overcap_blocks, "tool_use"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    messages_sse_response(
                        vec![serde_json::json!({ "type": "text", "text": "done after resample" })],
                        "end_turn",
                    ),
                );
                let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
                let agent_with_img = test_agent_with_tools(vec![
                    ToolConfig::for_tool::<TodoWriteTool>(),
                    ToolConfig::for_tool::<SearchTool>(),
                    ToolConfig::for_tool::<UseTool>(),
                    ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::image_gen::ImageGenTool,
                    >(),
                ])
                .await;
                *actor.agent.borrow_mut() = agent_with_img;
                actor
                    .workspace_ops
                    .bind_local_session(
                        &actor.session_id_string(),
                        actor.tool_context.cwd.as_path().to_path_buf(),
                        actor.tool_context.hunk_tracker_handle.clone(),
                        actor.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .expect("bind m2 + image_gen tools");
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user("media resample case"));
                let res = actor
                    .process_conversation_turn_with_recovery(
                        "req-m2-overcap",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    )
                    .await;
                assert!(res.is_ok(), "resample turn should succeed: {:?}", res.err());
                assert_eq!(
                    server.request_count_for("/v1/messages"),
                    2,
                    "media over-cap must resample once"
                );
                let conv = actor.chat_state_handle.get_conversation().await;
                assert!(
                    conv.iter().all(|item| item.discovery().is_none()),
                    "discarded over-cap resample must mint no Discovery Call: {conv:#?}"
                );

            }
        })
        .await;
}

/// Acceptance #5 (C2 / C4): Messages twin of `tool_search_answer_arm_tests` — M2 row calls
/// `search_tool` + ordinary `todo_write`; second `/v1/messages` request carries
/// `tool_use(search_tool)` + `tool_result[tool_reference(shipping__lookup_eta)]` BEFORE the
/// ordinary `todo_write` `tool_result` in ONE user message, declares `shipping__lookup_eta` with
/// `defer_loading: true`, declares `search_tool`, and emits NO `tool_search_tool_bm25`.
#[tokio::test(flavor = "current_thread")]
async fn m2_answer_arm_messages_round_trip() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![
                        serde_json::json!({
                            "type": "tool_use",
                            "id": "toolu_m2_rt_search",
                            "name": SEARCH_TOOL_NAME,
                            "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                        }),
                        serde_json::json!({
                            "type": "tool_use",
                            "id": "toolu_m2_rt_todo",
                            "name": "todo_write",
                            "input": {
                                "merge": false,
                                "todos": [{
                                    "id": "t1",
                                    "content": "check eta",
                                    "status": "completed"
                                }]
                            }
                        }),
                    ],
                    "tool_use",
                ),
            );
            server.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![serde_json::json!({ "type": "text", "text": "ETA ready." })],
                    "end_turn",
                ),
            );
            let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
            actor
                .chat_state_handle
                .push_user_message(ConversationItem::user("find shipping eta and track todo"));

            let outcome = tokio::time::timeout(
                Duration::from_secs(30),
                actor.process_conversation_turn_with_recovery(
                    "req-m2-rt",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                    &mut Default::default(),
                ),
            )
            .await
            .expect("turn completes in time");
            pump_local_tasks().await;
            assert!(outcome.is_ok(), "M2 turn must succeed: {:?}", outcome.err());
            assert_eq!(
                server.request_count_for("/v1/messages"),
                2,
                "must execute turn 1 + turn 2 re-entry"
            );

            let bodies = server.request_bodies();
            let first = &bodies[0];
            let second = &bodies[1];

            // Turn 1 declares search_tool (C5), strips use_tool (C5), emits no bm25 (C7).
            let t1_tools = first["tools"].as_array().expect("turn 1 tools");
            assert!(
                t1_tools.iter().any(|t| t["name"] == SEARCH_TOOL_NAME),
                "M2 turn 1 must declare search_tool: {t1_tools:?}"
            );
            assert!(
                !t1_tools.iter().any(|t| t["name"] == "use_tool"),
                "M2 turn 1 must strip use_tool: {t1_tools:?}"
            );
            assert!(
                !t1_tools.iter().any(|t| {
                    matches!(
                        t.get("type").and_then(serde_json::Value::as_str),
                        Some("tool_search_tool_bm25_20251119" | "tool_search_tool_regex_20251119")
                    )
                }),
                "M2 turn 1 must emit no hosted bm25/regex server tool: {t1_tools:?}"
            );

            // Turn 2 declares the discovered tool with defer_loading: true.
            let t2_tools = second["tools"].as_array().expect("turn 2 tools");
            assert!(
                t2_tools.iter().any(|t| {
                    t["name"] == "shipping__lookup_eta" && t["defer_loading"] == true
                }),
                "Turn 2 must declare shipping__lookup_eta with defer_loading: true: {t2_tools:?}"
            );

            // Turn 2 messages carry assistant [tool_use(search_tool), tool_use(todo_write)]
            // followed by ONE user message carrying tool_result(search_tool)[tool_reference]
            // BEFORE tool_result(todo_write) (C2).
            let msgs = second["messages"].as_array().expect("turn 2 messages");
            let pair_idx = msgs
                .iter()
                .position(|m| {
                    m["role"] == "assistant"
                        && m["content"].as_array().is_some_and(|blocks| {
                            blocks.iter().any(|b| {
                                b["type"] == "tool_use"
                                    && b["id"] == "toolu_m2_rt_search"
                                    && b["name"] == SEARCH_TOOL_NAME
                            })
                        })
                })
                .expect("Turn 2 assistant must carry tool_use(search_tool)");
            let user_msg = msgs
                .get(pair_idx + 1)
                .expect("user message immediately follows assistant");
            assert_eq!(user_msg["role"], "user");
            let user_blocks = user_msg["content"].as_array().expect("user blocks");
            assert!(user_blocks.len() >= 2, "both tool_results in one user message: {user_blocks:?}");
            assert_eq!(user_blocks[0]["type"], "tool_result");
            assert_eq!(user_blocks[0]["tool_use_id"], "toolu_m2_rt_search");
            let refs = user_blocks[0]["content"]
                .as_array()
                .expect("tool_reference block array");
            assert!(
                refs.iter().any(|r| {
                    r["type"] == "tool_reference" && r["tool_name"] == "shipping__lookup_eta"
                }),
                "search_tool result must carry tool_reference for shipping__lookup_eta: {refs:?}"
            );
            assert_eq!(user_blocks[1]["type"], "tool_result");
            assert_eq!(user_blocks[1]["tool_use_id"], "toolu_m2_rt_todo");

            // Stored M2 items carry no `id` key (binding condition 3).
            let conv = actor.chat_state_handle.get_conversation().await;
            let disc: Vec<_> = conv.iter().filter_map(ConversationItem::discovery).collect();
            assert_eq!(disc.len(), 2, "stored Call + Output");
            assert_eq!(disc[0].kind(), ToolSearchKind::Call);
            assert_eq!(disc[1].kind(), ToolSearchKind::Output);
            assert!(disc[0].id().is_none() && disc[0].raw().get("id").is_none());
            assert!(disc[1].id().is_none() && disc[1].raw().get("id").is_none());


        })
        .await;
}

/// Acceptance #8 (C5): on a Messages Client row, `search_tool` survives `switch_projection.rs`,
/// `turn.rs`, and `sampler_turn.rs`, while `use_tool` is stripped at all three; on Messages Server,
/// both are stripped.
#[tokio::test(flavor = "current_thread")]
async fn m2_carrier_declared_all_strip_sites_agree() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // 1. Client row: turn request sends search_tool and strips use_tool (both turn.rs
            //    and sampler_turn.rs project_bridge_declarations agree).
            let server = MockInferenceServer::start().await.expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![serde_json::json!({ "type": "text", "text": "ok" })],
                    "end_turn",
                ),
            );
            let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
            actor
                .chat_state_handle
                .push_user_message(ConversationItem::user("check strip sites"));
            let res = actor
                .process_conversation_turn_with_recovery(
                    "req-c5-client",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                    &mut Default::default(),
                )
                .await;
            assert!(res.is_ok(), "client row turn must pass bridge projection: {:?}", res.err());
            let body = &server.request_bodies()[0];
            let tool_names: Vec<&str> = body["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .filter_map(|t| t.get("name").and_then(serde_json::Value::as_str))
                .collect();
            assert!(
                tool_names.contains(&SEARCH_TOOL_NAME),
                "Messages Client row must keep search_tool across turn.rs & sampler_turn.rs: {tool_names:?}"
            );
            assert!(
                !tool_names.contains(&"use_tool"),
                "Messages Client row must strip use_tool: {tool_names:?}"
            );


            // 2. Server row: both search_tool and use_tool are stripped.
            let server2 = MockInferenceServer::start().await.expect("mock server");
            server2.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![serde_json::json!({ "type": "text", "text": "ok" })],
                    "end_turn",
                ),
            );
            let actor2 = configure_m2_messages_actor(&server2, ToolSearchMode::Server).await;
            actor2
                .chat_state_handle
                .push_user_message(ConversationItem::user("check server strip"));
            let res2 = actor2
                .process_conversation_turn_with_recovery(
                    "req-c5-server",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                    &mut Default::default(),
                )
                .await;
            assert!(res2.is_ok(), "server row turn succeeds: {:?}", res2.err());
            let body2 = &server2.request_bodies()[0];
            let tool_names2: Vec<&str> = body2["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .filter_map(|t| t.get("name").and_then(serde_json::Value::as_str))
                .collect();
            assert!(
                !tool_names2.contains(&SEARCH_TOOL_NAME) && !tool_names2.contains(&"use_tool"),
                "Messages Server row must strip both search_tool and use_tool: {tool_names2:?}"
            );

        })
        .await;
}

/// Acceptance #9 (C6): client-kind discovery pair demotes Selected to Inactive and the
/// form latch holds until compaction clears it.
#[tokio::test(flavor = "current_thread")]
async fn m2_client_discovery_demotes_selected() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let history_with_client_pair = vec![
                ConversationItem::user("search"),
                ConversationItem::Discovery {
                    item: ToolSearchItem::client_call(
                        "toolu_c6_1",
                        serde_json::json!({ "query": "shipping", "max_results": 3 }),
                    ),
                },
                ConversationItem::assistant(""),
                ConversationItem::Discovery {
                    item: ToolSearchItem::client_answer("toolu_c6_1", vec![]),
                },
            ];
            let demoted = super::switch_projection::demote_selected_for_client_discovery(
                NativeHistoryRequirement::Selected,
                &history_with_client_pair,
            );
            assert_eq!(
                demoted,
                NativeHistoryRequirement::Inactive,
                "C6: client-kind discovery must demote Selected -> Inactive"
            );

            // Form latch holds Inactive even if history is cleared, until compaction resets it.
            let server = MockInferenceServer::start().await.expect("mock server");
            let actor = configure_m2_messages_actor(&server, ToolSearchMode::Server).await;
            let specs = vec![xai_grok_sampling_types::ToolSpec {
                name: "read_file".to_owned(),
                description: None,
                parameters: serde_json::json!({"type": "object"}),
                exposure: ToolExposure::Deferred,
                namespace: None,
            }];
            actor.native_form_latch.lock().d2_sent_since_cut = true;
            let latched_mode = super::switch_projection::ROW_SELECTOR_OPT_IN
                .scope((), async {
                let vote = super::switch_projection::vote_native_history(
                    &ApiBackend::Messages,
                    true,
                    ToolSearchMode::Server,
                    &specs,
                    |s| s.name.as_str(),
                );
                actor.settle_native_mode(vote).await
            })
            .await;
            assert_eq!(
                latched_mode,
                NativeHistoryRequirement::Inactive,
                "C6 form latch must hold Inactive until compaction resets d2_sent_since_cut"
            );

        })
        .await;
}

/// Acceptance #29 (shell half): exercises every commit-to-answer window await/exit point
/// (`turn.rs:4311` record_response_items, `:4316` resolve_primary_native, `:4320` native_inputs_held,
/// `:4328` hold_or_push_user_item `?` error exit, `:4409` send_tool_search_close) and verifies
/// `ReleaseAnswerWindowGuard` sends `ReleaseAnswerWindow`, runs C11, and flushes deferred pushes
/// after the inserted Outputs.
#[tokio::test(flavor = "current_thread")]
async fn c10_window_released_on_every_exit_turn_aborts() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // Sites 1, 2, 3: abort at record_response_items (:4311), resolve_primary_native (:4316),
            // and native_inputs_held (:4320, via max_tokens + LengthSalvage).
            for (site, stop_reason) in [
                ("after_record_response", "tool_use"),
                ("after_resolve_primary_native", "tool_use"),
                ("after_native_inputs_held", "max_tokens"),
            ] {
                let server = MockInferenceServer::start().await.expect("mock server");
                let call_id = format!("toolu_abort_{site}");
                server.enqueue_response(
                    "/v1/messages",
                    messages_sse_response(
                        vec![serde_json::json!({
                            "type": "tool_use",
                            "id": call_id,
                            "name": SEARCH_TOOL_NAME,
                            "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                        })],
                        stop_reason,
                    ),
                );
                let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user(format!("abort at {site}")));
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                let (_resume_tx, resume_rx) = tokio::sync::oneshot::channel();
                super::turn::M2_WINDOW_ABORT_HOOK.with(|slot| {
                    *slot.borrow_mut() = Some((site, ready_tx, resume_rx));
                });
                let turn_actor = actor.clone();
                let turn_handle = tokio::task::spawn_local(async move {
                    let _ = turn_actor
                        .process_conversation_turn_with_recovery(
                            "req-abort-win",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(Some(2)),
                            &mut Default::default(),
                        )
                        .await;
                });
                tokio::time::timeout(Duration::from_secs(5), ready_rx)
                    .await
                    .unwrap_or_else(|_| panic!("turn must reach hook {site}"))
                    .expect("hook signaled");

                let ack_h = actor.chat_state_handle.clone();
                let deferred_msg = format!("deferred-at-{site}");
                let deferred_msg_clone = deferred_msg.clone();
                let ack_task = tokio::task::spawn_local(async move {
                    ack_h
                        .push_user_message_and_ack(ConversationItem::user(deferred_msg_clone))
                        .await
                });
                let _ = actor.chat_state_handle.get_conversation().await;
                assert!(
                    !ack_task.is_finished(),
                    "user push must be deferred while paused at {site}"
                );
                turn_handle.abort();
                let _ = turn_handle.await;

                tokio::time::timeout(Duration::from_secs(5), ack_task)
                    .await
                    .unwrap_or_else(|_| panic!("drop guard at {site} must flush deferred push"))
                    .expect("ack ok");
                let conv = actor.chat_state_handle.get_conversation().await;
                let out_pos = conv
                    .iter()
                    .position(|i| {
                        i.discovery()
                            .is_some_and(|d| d.is_client_output() && d.call_id() == Some(&call_id))
                    })
                    .unwrap_or_else(|| panic!("C11 Output missing after abort at {site}: {conv:#?}"));
                let user_pos = conv
                    .iter()
                    .position(|i| {
                        matches!(i, ConversationItem::User(u) if u.content.iter().any(|p| matches!(p, xai_grok_sampling_types::ContentPart::Text { text } if text.as_ref() == deferred_msg)))
                    })
                    .unwrap_or_else(|| panic!("deferred push missing after abort at {site}: {conv:#?}"));
                assert!(
                    out_pos < user_pos,
                    "C11 Output must sit before flushed user push at {site}"
                );
            }

            // Site 4: `?` error exit at hold_or_push_user_item (:4328) WITHOUT cancel.
            {
                let server = MockInferenceServer::start().await.expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    messages_sse_response(
                        vec![serde_json::json!({
                            "type": "tool_use",
                            "id": "toolu_err_4328",
                            "name": SEARCH_TOOL_NAME,
                            "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                        })],
                        "max_tokens",
                    ),
                );
                let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
                // Mark held_input terminal so native_inputs_held() is true and hold_or_push_user_item returns Err (`?`).
                actor.state.lock().await.message_delivery.held_input.terminal = true;
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user("err exit at 4328"));
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
                super::turn::M2_WINDOW_ABORT_HOOK.with(|slot| {
                    *slot.borrow_mut() =
                        Some(("before_hold_or_push_length_reminder", ready_tx, resume_rx));
                });
                let turn_actor = actor.clone();
                let turn_handle = tokio::task::spawn_local(async move {
                    turn_actor
                        .process_conversation_turn_with_recovery(
                            "req-err-4328",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(Some(2)),
                            &mut Default::default(),
                        )
                        .await
                });
                tokio::time::timeout(Duration::from_secs(5), ready_rx)
                    .await
                    .expect("turn must reach hold_or_push_user_item")
                    .expect("hook signaled");
                let ack_h = actor.chat_state_handle.clone();
                let ack_task = tokio::task::spawn_local(async move {
                    ack_h
                        .push_user_message_and_ack(ConversationItem::user("deferred-at-4328"))
                        .await
                });
                let _ = actor.chat_state_handle.get_conversation().await;
                assert!(!ack_task.is_finished(), "deferred before :4328 `?` error");
                // Let the turn resume and hit the `?` error exit without cancelling.
                let _ = resume_tx.send(());
                let res = tokio::time::timeout(Duration::from_secs(5), turn_handle)
                    .await
                    .expect("turn exits on ?")
                    .expect("join ok");
                assert!(res.is_err(), ":4328 hold_or_push_user_item must exit via `?`");
                tokio::time::timeout(Duration::from_secs(5), ack_task)
                    .await
                    .expect("drop guard on `?` exit must flush deferred push")
                    .expect("ack ok");
                let conv = actor.chat_state_handle.get_conversation().await;
                let out_pos = conv
                    .iter()
                    .position(|i| {
                        i.discovery().is_some_and(|d| {
                            d.is_client_output() && d.call_id() == Some("toolu_err_4328")
                        })
                    })
                    .expect("C11 Output after `?` exit");
                let user_pos = conv
                    .iter()
                    .position(|i| {
                        matches!(i, ConversationItem::User(u) if u.content.iter().any(|p| matches!(p, xai_grok_sampling_types::ContentPart::Text { text } if text.as_ref() == "deferred-at-4328")))
                    })
                    .expect("deferred push flushed after `?` exit");
                assert!(out_pos < user_pos);
            }

            // Site 5: abort at send_tool_search_close (:4409) between two Calls in one response.
            {
                let server = MockInferenceServer::start().await.expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    messages_sse_response(
                        vec![
                            serde_json::json!({
                                "type": "tool_use",
                                "id": "toolu_two_1",
                                "name": SEARCH_TOOL_NAME,
                                "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                            }),
                            serde_json::json!({
                                "type": "tool_use",
                                "id": "toolu_two_2",
                                "name": SEARCH_TOOL_NAME,
                                "input": { "query": "select:billing__get_invoice", "max_results": 3 }
                            }),
                        ],
                        "tool_use",
                    ),
                );
                let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user("abort at 4409"));
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                let (_resume_tx, resume_rx) = tokio::sync::oneshot::channel();
                super::turn::M2_WINDOW_ABORT_HOOK.with(|slot| {
                    *slot.borrow_mut() = Some(("after_send_tool_search_close", ready_tx, resume_rx));
                });
                let turn_actor = actor.clone();
                let turn_handle = tokio::task::spawn_local(async move {
                    let _ = turn_actor
                        .process_conversation_turn_with_recovery(
                            "req-abort-4409",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(None),
                            &mut Default::default(),
                        )
                        .await;
                });
                tokio::time::timeout(Duration::from_secs(5), ready_rx)
                    .await
                    .expect("turn must reach send_tool_search_close")
                    .expect("hook signaled");
                let ack_h = actor.chat_state_handle.clone();
                let ack_task = tokio::task::spawn_local(async move {
                    ack_h
                        .push_user_message_and_ack(ConversationItem::user("deferred-at-4409"))
                        .await
                });
                let _ = actor.chat_state_handle.get_conversation().await;
                assert!(
                    !ack_task.is_finished(),
                    "window must stay open for second Call while paused at :4409"
                );
                turn_handle.abort();
                let _ = turn_handle.await;
                tokio::time::timeout(Duration::from_secs(5), ack_task)
                    .await
                    .expect("drop guard at :4409 must flush deferred push")
                    .expect("ack ok");
                let conv = actor.chat_state_handle.get_conversation().await;
                let out1 = conv
                    .iter()
                    .find_map(|i| {
                        i.discovery()
                            .filter(|d| d.is_client_output() && d.call_id() == Some("toolu_two_1"))
                    })
                    .expect("first Call kept its real Output");
                assert_eq!(out1.tools().len(), 1, "first Call real hit survived");
                let out2_pos = conv
                    .iter()
                    .position(|i| {
                        i.discovery().is_some_and(|d| {
                            d.is_client_output() && d.call_id() == Some("toolu_two_2")
                        })
                    })
                    .expect("second Call got C11 zero-hit Output");
                let user_pos = conv
                    .iter()
                    .position(|i| {
                        matches!(i, ConversationItem::User(u) if u.content.iter().any(|p| matches!(p, xai_grok_sampling_types::ContentPart::Text { text } if text.as_ref() == "deferred-at-4409")))
                    })
                    .expect("deferred push flushed after second Output");
                assert!(out2_pos < user_pos);
            }
        })
        .await;
}

/// F1 + F2 shell integration test: abort turn A mid-window, start turn B with a live
/// client discovery Call, verify that turn A's late scoped `ReleaseAnswerWindowGuard`
/// never closes turn B's live window and that turn B's real hits survive end-to-end.
#[tokio::test(flavor = "current_thread")]
async fn c10_f1_shell_aborted_turn_late_release_preserves_next_turn() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            // Turn A: commits toolu_shell_a and pauses at after_record_response.
            server.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![serde_json::json!({
                        "type": "tool_use",
                        "id": "toolu_shell_a",
                        "name": SEARCH_TOOL_NAME,
                        "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                    })],
                    "tool_use",
                ),
            );
            // Turn B: commits toolu_shell_b, answers with shipping__lookup_eta, then finishes.
            server.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![serde_json::json!({
                        "type": "tool_use",
                        "id": "toolu_shell_b",
                        "name": SEARCH_TOOL_NAME,
                        "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                    })],
                    "tool_use",
                ),
            );
            server.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![serde_json::json!({ "type": "text", "text": "Turn B done." })],
                    "end_turn",
                ),
            );

            let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
            actor
                .chat_state_handle
                .push_user_message(ConversationItem::user("turn A"));

            let (ready_a_tx, ready_a_rx) = tokio::sync::oneshot::channel();
            let (_resume_a_tx, resume_a_rx) = tokio::sync::oneshot::channel();
            super::turn::M2_WINDOW_ABORT_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(("after_record_response", ready_a_tx, resume_a_rx));
            });
            let actor_a = actor.clone();
            let handle_a = tokio::task::spawn_local(async move {
                let _ = actor_a
                    .process_conversation_turn_with_recovery(
                        "req-shell-f1-a",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    )
                    .await;
            });
            tokio::time::timeout(Duration::from_secs(5), ready_a_rx)
                .await
                .expect("Turn A reaches after_record_response")
                .expect("hook A signaled");

            // Simulate cancel repair closing Turn A BEFORE Turn A's future finishes dropping.
            actor
                .chat_state_handle
                .repair_dangling_after_harness_halt("user_cancel", std::collections::HashMap::new());
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("turn B"))
                .await;

            // Start Turn B and pause it mid-window with its live Call `toolu_shell_b`.
            let (ready_b_tx, ready_b_rx) = tokio::sync::oneshot::channel();
            let (resume_b_tx, resume_b_rx) = tokio::sync::oneshot::channel();
            super::turn::M2_WINDOW_ABORT_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(("after_record_response", ready_b_tx, resume_b_rx));
            });
            let actor_b = actor.clone();
            let handle_b = tokio::task::spawn_local(async move {
                actor_b
                    .process_conversation_turn_with_recovery(
                        "req-shell-f1-b",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    )
                    .await
            });
            tokio::time::timeout(Duration::from_secs(5), ready_b_rx)
                .await
                .expect("Turn B reaches after_record_response")
                .expect("hook B signaled");

            // Queue a deferred user push during Turn B's open window.
            let ack_h = actor.chat_state_handle.clone();
            let deferred_b = tokio::task::spawn_local(async move {
                ack_h
                    .push_user_message_and_ack(ConversationItem::user("deferred-during-shell-b"))
                    .await
            });
            let _ = actor.chat_state_handle.get_conversation().await;
            assert!(!deferred_b.is_finished(), "Turn B window is open");

            // NOW abort Turn A so its `ReleaseAnswerWindowGuard` drops asynchronously while
            // Turn B's live Call `toolu_shell_b` is in flight!
            handle_a.abort();
            let _ = handle_a.await;
            let mid_conv = actor.chat_state_handle.get_conversation().await;
            assert!(
                !deferred_b.is_finished(),
                "Turn A's late drop guard must NOT close Turn B's window"
            );
            assert!(
                !mid_conv.iter().any(|i| i
                    .discovery()
                    .is_some_and(|d| d.is_client_output() && d.call_id() == Some("toolu_shell_b"))),
                "Turn A's late drop guard must NOT zero-hit Turn B's live Call: {mid_conv:#?}"
            );

            // Resume Turn B and confirm its real hits survive and unblock deferred_b.
            let _ = resume_b_tx.send(());
            let outcome_b = tokio::time::timeout(Duration::from_secs(10), handle_b)
                .await
                .expect("Turn B finishes")
                .expect("Turn B join ok");
            assert!(
                outcome_b.is_ok(),
                "Turn B must succeed without hitting C10 backstop: {:?}",
                outcome_b.err()
            );
            tokio::time::timeout(Duration::from_secs(5), deferred_b)
                .await
                .expect("deferred push flushed after Turn B's real answer")
                .expect("ack ok");

            let final_conv = actor.chat_state_handle.get_conversation().await;
            let b_outputs: Vec<_> = final_conv
                .iter()
                .filter_map(ConversationItem::discovery)
                .filter(|d| d.is_client_output() && d.call_id() == Some("toolu_shell_b"))
                .collect();
            assert_eq!(b_outputs.len(), 1);
            assert_eq!(
                b_outputs[0].tools().len(),
                1,
                "Turn B's real hit (shipping__lookup_eta) must survive"
            );
        })
        .await;
}

/// Apex r1 item 3 + `steer-m2-swap-revert.md` / `steer-m2-atomic-clear.md` #3:
/// `row_native_history_eligible` returns `Inactive` for `Messages` +
/// `ToolSearchMode::Client` (M2), while keeping `Selected` for `Messages` + `Server` (and
/// legacy `Off` with `supports_search_tool = true`), `vote_native_history` /
/// `current_row_native_history` under `ROW_SELECTOR_OPT_IN` honor that gate, and the native
/// switch store path (`apply_switch_projection` / `apply_native_switch_projection`) refuses
/// M2 rows so `pending_projection` stays `None`.
#[tokio::test(flavor = "current_thread")]
async fn m2_client_row_never_selects_native() {
    assert_eq!(
        super::switch_projection::row_native_history_eligible(
            ApiBackend::Messages,
            true,
            ToolSearchMode::Client,
            true,
        ),
        NativeHistoryRequirement::Inactive,
        "Messages + ToolSearchMode::Client must be Inactive for native history"
    );
    assert_eq!(
        super::switch_projection::row_native_history_eligible(
            ApiBackend::Messages,
            true,
            ToolSearchMode::Server,
            true,
        ),
        NativeHistoryRequirement::Selected,
        "Messages + ToolSearchMode::Server with searchable tools remains Selected"
    );
    assert_eq!(
        super::switch_projection::row_native_history_eligible(
            ApiBackend::Messages,
            true,
            ToolSearchMode::Off,
            true,
        ),
        NativeHistoryRequirement::Selected,
        "legacy supports_search_tool=true Messages row (tool_search=Off) remains Selected"
    );
    assert_eq!(
        super::switch_projection::row_native_history_eligible(
            ApiBackend::Responses,
            true,
            ToolSearchMode::Client,
            true,
        ),
        NativeHistoryRequirement::Inactive
    );

    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            let client_actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
            let server_actor = configure_m2_messages_actor(&server, ToolSearchMode::Server).await;

            let specs = vec![xai_grok_sampling_types::ToolSpec {
                name: "read_file".to_owned(),
                description: None,
                parameters: serde_json::json!({"type": "object"}),
                exposure: ToolExposure::Deferred,
                namespace: None,
            }];

            super::switch_projection::ROW_SELECTOR_OPT_IN
                .scope((), async {
                    let client_vote = super::switch_projection::vote_native_history(
                        &ApiBackend::Messages,
                        true,
                        ToolSearchMode::Client,
                        &specs,
                        |s| s.name.as_str(),
                    );
                    assert_eq!(
                        client_vote.settle(&[]),
                        NativeHistoryRequirement::Inactive,
                        "vote_native_history must resolve Inactive on Messages + Client"
                    );
                    assert_eq!(
                        client_actor.current_row_native_history().await,
                        NativeHistoryRequirement::Inactive,
                        "current_row_native_history must resolve Inactive on Messages + Client"
                    );
                    assert_eq!(
                        server_actor.current_row_native_history().await,
                        NativeHistoryRequirement::Selected,
                        "current_row_native_history must stay Selected on Messages + Server"
                    );

                    // Shell native switch store path on an M2 row:
                    // (a) settled vote routes through the inactive arm (never native switch store);
                    // (b) even if `Selected` is passed directly to `apply_switch_projection`,
                    // `apply_native_switch_projection` refuses the M2 row and `pending_projection`
                    // stays `None`.
                    let config = client_actor
                        .chat_state_handle
                        .get_sampling_config()
                        .await
                        .expect("client config");
                    let admission = xai_grok_sampling_types::SearchAdmission::for_row(
                        config.supports_search_tool,
                        &specs,
                    );
                    let route = xai_grok_sampling_types::conversation::projection::TargetRoute::new(
                        ApiBackend::Messages,
                        xai_grok_sampling_types::conversation::projection::Boundary::Vertex,
                        admission,
                    );
                    let inactive_outcome = client_actor
                        .apply_switch_projection(
                            &config.model,
                            None,
                            &route,
                            client_vote.settle(&[]),
                        )
                        .await;
                    assert!(
                        matches!(
                            inactive_outcome,
                            super::switch_projection::SwitchProjectionOutcome::Stored(_)
                        ),
                        "settled M2 vote must take the inactive (Stored) switch projection arm"
                    );
                    let domain =
                        xai_grok_sampling_types::conversation::projection::NativeReplayDomain {
                            backend: ApiBackend::Messages,
                            dialect: xai_grok_sampling_types::conversation::projection::NativeReplayDialect::Messages,
                            model: config.model.clone(),
                            row: config.model.clone(),
                            provider: "offline".into(),
                            deployment: "unit".into(),
                            deployment_revision: "1".into(),
                            endpoint: format!("{}/messages", config.base_url),
                            principal: "nonsecret-unit".into(),
                        };
                    let forced_outcome = super::switch_projection::HISTORY_S3_TEST_DOMAIN
                        .scope(
                            domain,
                            client_actor.apply_switch_projection(
                                &config.model,
                                None,
                                &route,
                                NativeHistoryRequirement::Selected,
                            ),
                        )
                        .await;
                    assert!(
                        matches!(
                            forced_outcome,
                            super::switch_projection::SwitchProjectionOutcome::Native(Err(
                                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::UnknownIdentity
                            ))
                        ),
                        "native switch store on M2 row must be refused with UnknownIdentity"
                    );
                    assert_eq!(
                        client_actor
                            .chat_state_handle
                            .native_projection_pending()
                            .await,
                        Some(false),
                        "pending_projection must stay None after refused M2 native switch store"
                    );
                })
                .await;
        })
        .await;
}

/// Acceptance #32 (F2): cancel during the M2 answer arm with a LIVE `JoinHandle`
/// (installed via `maybe_start_running_task` -> `AgentTask::new_prompt`, NOT
/// `AgentTask::new` which passes `None`). `cancel_running_task` aborts and joins
/// the live turn task BEFORE `repair_dangling_after_harness_halt`, so exactly one
/// Output exists for `c1`, no user item lands between the Call and its Output, and
/// debug builds do not panic.
#[tokio::test(flavor = "current_thread")]
async fn c10_cancel_race_skip_keeps_one_output() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            // Part 1: cancel right before `push_unreported_model_output` inside the answer arm.
            server.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![serde_json::json!({
                        "type": "tool_use",
                        "id": "c1",
                        "name": SEARCH_TOOL_NAME,
                        "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                    })],
                    "tool_use",
                ),
            );
            // Part 2: cancel right after `push_unreported_model_output` (at `after_send_tool_search_close`).
            server.enqueue_response(
                "/v1/messages",
                messages_sse_response(
                    vec![serde_json::json!({
                        "type": "tool_use",
                        "id": "c2",
                        "name": SEARCH_TOOL_NAME,
                        "input": { "query": "select:shipping__lookup_eta", "max_results": 3 }
                    })],
                    "tool_use",
                ),
            );

            let actor = configure_m2_messages_actor(&server, ToolSearchMode::Client).await;
            let (completion_tx, _completion_rx) =
                tokio::sync::mpsc::unbounded_channel::<super::turn_task::TurnCompletionMsg>();
            let esc = || crate::session::CancelOptions {
                cancel_subagents: true,
                trigger: Some(crate::session::CancelTrigger::Esc),
                user_initiated: true,
                ..Default::default()
            };

            // --- Part 1: cancel paused right before `push_unreported_model_output` for `c1` ---
            let (ready1_tx, ready1_rx) = tokio::sync::oneshot::channel();
            let (resume1_tx, resume1_rx) = tokio::sync::oneshot::channel();
            super::turn::M2_WINDOW_ABORT_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(("before_push_answer_output", ready1_tx, resume1_rx));
            });

            let (item1, rpc_rx1) = super::support::user_item_with_rx("prompt-c1", "owner");
            actor.state.lock().await.pending_inputs.push_back(item1);
            actor
                .clone()
                .maybe_start_running_task(completion_tx.clone())
                .await;
            assert!(
                actor
                    .state
                    .lock()
                    .await
                    .running_task
                    .as_ref()
                    .expect("live AgentTask installed")
                    .has_join_handle(),
                "must exercise the real AgentTask::new_prompt path with a live JoinHandle"
            );

            tokio::time::timeout(Duration::from_secs(5), ready1_rx)
                .await
                .expect("turn reaches before_push_answer_output")
                .expect("hook signaled");

            // Queue a concurrent user push while c1's answer_window is open; C10 must defer it.
            let ack_h1 = actor.chat_state_handle.clone();
            let deferred1 = tokio::task::spawn_local(async move {
                ack_h1
                    .push_user_message_and_ack(ConversationItem::user(
                        "interjection-during-c1-cancel-race",
                    ))
                    .await
            });
            let conv1_before_cancel = actor.chat_state_handle.get_conversation().await;
            assert!(
                !deferred1.is_finished(),
                "user push must be deferred while c1's answer_window is open"
            );
            assert!(
                conv1_before_cancel.iter().any(|i| {
                    i.discovery().is_some_and(|d| {
                        d.kind() == ToolSearchKind::Call && d.call_id() == Some("c1")
                    })
                }),
                "Call c1 must already be committed before cancel: {conv1_before_cancel:#?}"
            );
            assert!(
                !conv1_before_cancel.iter().any(|i| {
                    i.discovery().is_some_and(|d| {
                        d.kind() == ToolSearchKind::Output && d.call_id() == Some("c1")
                    })
                }),
                "no Output for c1 may exist before cancel: {conv1_before_cancel:#?}"
            );

            // Real cancel path (`cancel_subagents: false` exercises `cancel.rs:754-756`
            // `aborted_join_handle.await` directly before `repair_dangling_after_harness_halt`).
            let cancel_keep_subagents = crate::session::CancelOptions {
                cancel_subagents: false,
                trigger: Some(crate::session::CancelTrigger::Esc),
                user_initiated: true,
                ..Default::default()
            };
            let outcome1 = actor.cancel_running_task(cancel_keep_subagents).await;
            drop(resume1_tx);
            assert!(outcome1.turn_stopped, "cancel must stop the live turn");
            assert_eq!(
                rpc_rx1
                    .await
                    .expect("cancel resolves prompt RPC")
                    .map(|ok| ok.stop_reason),
                Ok(acp::StopReason::Cancelled)
            );
            tokio::time::timeout(Duration::from_secs(5), deferred1)
                .await
                .expect("deferred push flushes after cancel release")
                .expect("deferred push ack ok");
            pump_local_tasks().await;

            let conv1 = actor.chat_state_handle.get_conversation().await;
            let c1_call_pos = conv1
                .iter()
                .position(|i| {
                    i.discovery()
                        .is_some_and(|d| d.kind() == ToolSearchKind::Call && d.call_id() == Some("c1"))
                })
                .expect("Call c1 committed in history");
            let c1_output_positions: Vec<usize> = conv1
                .iter()
                .enumerate()
                .filter_map(|(idx, i)| {
                    i.discovery()
                        .is_some_and(|d| d.is_client_output() && d.call_id() == Some("c1"))
                        .then_some(idx)
                })
                .collect();
            assert_eq!(
                c1_output_positions.len(),
                1,
                "exactly one Output for call c1 after cancel race: {conv1:#?}"
            );
            let c1_out_pos = c1_output_positions[0];
            assert!(
                c1_out_pos > c1_call_pos,
                "Output for c1 must follow Call c1"
            );
            assert!(
                !conv1[c1_call_pos..c1_out_pos]
                    .iter()
                    .any(|i| matches!(i, ConversationItem::User(_))),
                "no User item may appear between Call c1 and its Output: {conv1:#?}"
            );
            let deferred1_pos = conv1
                .iter()
                .position(|i| {
                    matches!(i, ConversationItem::User(u) if u.content.iter().any(|p| {
                        matches!(p, xai_grok_sampling_types::ContentPart::Text { text } if text.as_ref() == "interjection-during-c1-cancel-race")
                    }))
                })
                .expect("deferred user push flushed to history");
            assert!(
                deferred1_pos > c1_out_pos,
                "deferred user push must land strictly after c1 Output: {conv1:#?}"
            );

            // --- Part 2: cancel right after `push_unreported_model_output` for `c2` ---
            let (ready2_tx, ready2_rx) = tokio::sync::oneshot::channel();
            let (resume2_tx, resume2_rx) = tokio::sync::oneshot::channel();
            super::turn::M2_WINDOW_ABORT_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(("after_send_tool_search_close", ready2_tx, resume2_rx));
            });

            let (item2, rpc_rx2) = super::support::user_item_with_rx("prompt-c2", "owner");
            actor.state.lock().await.pending_inputs.push_back(item2);
            actor
                .clone()
                .maybe_start_running_task(completion_tx.clone())
                .await;
            assert!(
                actor
                    .state
                    .lock()
                    .await
                    .running_task
                    .as_ref()
                    .expect("live AgentTask installed for turn 2")
                    .has_join_handle(),
                "turn 2 must also hold a live JoinHandle"
            );

            tokio::time::timeout(Duration::from_secs(5), ready2_rx)
                .await
                .expect("turn 2 reaches after_send_tool_search_close")
                .expect("hook 2 signaled");

            let outcome2 = actor.cancel_running_task(esc()).await;
            drop(resume2_tx);
            assert!(outcome2.turn_stopped);
            assert_eq!(
                rpc_rx2
                    .await
                    .expect("cancel resolves turn 2 RPC")
                    .map(|ok| ok.stop_reason),
                Ok(acp::StopReason::Cancelled)
            );
            pump_local_tasks().await;

            let conv2 = actor.chat_state_handle.get_conversation().await;
            let c2_call_pos = conv2
                .iter()
                .position(|i| {
                    i.discovery()
                        .is_some_and(|d| d.kind() == ToolSearchKind::Call && d.call_id() == Some("c2"))
                })
                .expect("Call c2 committed in history");
            let c2_outputs: Vec<(usize, usize)> = conv2
                .iter()
                .enumerate()
                .filter_map(|(idx, i)| {
                    i.discovery()
                        .filter(|d| d.is_client_output() && d.call_id() == Some("c2"))
                        .map(|d| (idx, d.tools().len()))
                })
                .collect();
            assert_eq!(
                c2_outputs.len(),
                1,
                "exactly one Output for call c2 after post-push cancel: {conv2:#?}"
            );
            assert_eq!(
                c2_outputs[0].1, 1,
                "real hit for c2 must be preserved when cancel lands after push_unreported_model_output"
            );
            assert!(
                !conv2[c2_call_pos..c2_outputs[0].0]
                    .iter()
                    .any(|i| matches!(i, ConversationItem::User(_))),
                "no User item may appear between Call c2 and its Output: {conv2:#?}"
            );
        })
        .await;
}
