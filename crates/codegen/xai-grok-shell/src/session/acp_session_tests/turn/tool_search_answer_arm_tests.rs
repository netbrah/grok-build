//! Exercise bounded search, acceptance, replay, and progress through the real
//! turn loop. Loopback Responses and Interactions use the portable carrier.

use super::rate_limit_backoff_tests::{SessionKind, actor_under_test, pump_local_tasks};
use super::support::test_grok_build_agent_with_todo;
use super::*;
use std::time::Duration;
use xai_grok_test_support::{
    MockInferenceServer, MockModelEntry, ScriptedResponse,
    sse::{responses_api_completed_only_events, with_terminal_output_items},
};

/// The turn future needs a session-sized stack (spawn.rs: 8 MiB); default test
/// stacks overflow.
fn on_session_stack(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(test)
        .expect("spawn test thread")
        .join()
        .expect("test thread panicked");
}

fn run_paused<F: std::future::Future>(fut: impl FnOnce() -> F) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("test runtime");
    let local = tokio::task::LocalSet::new();
    rt.block_on(local.run_until(async move {
        fut().await;
    }));
}

/// No sampler-internal retries: request counts map 1:1 to submissions, so a
/// delta of exactly two is exactly "the arm continued once".
fn sampler_no_retries() -> xai_grok_sampler::RetryPolicy {
    xai_grok_sampler::RetryPolicy {
        max_retries: 0,
        ..Default::default()
    }
}

/// The banked client-executed call (`probe2-client-full.raw`, the only
/// client-executed call in the corpus): the provider stops after minting the
/// call; the answer is the harness's to author.
fn lone_client_call_item(call_id: &str) -> serde_json::Value {
    serde_json::json!({
        "id": format!("tsc_{call_id}"),
        "arguments": { "query": "shipping ETA lookup by order ID", "limit": 5 },
        "call_id": call_id,
        "execution": "client",
        "status": "completed",
        "type": "tool_search_call"
    })
}

/// A canned discovery-only response: `response.completed` whose `output`
/// carries only the given client-executed call(s). The terminal `output`
/// array is what the stream decoder hands to the decode seam
/// (`xai-grok-sampler/src/stream/responses.rs:821`).
fn discovery_only_response(items: &[serde_json::Value]) -> ScriptedResponse {
    let events =
        with_terminal_output_items(responses_api_completed_only_events("test"), items.to_vec());
    ScriptedResponse::sse(events)
}

/// A Codex family hint alone does not authorize native Responses search.
async fn seed_codex_family(actor: &Arc<SessionActor>) {
    let mut entry = crate::agent::config::ModelEntry::fallback(
        "test",
        &crate::agent::config::EndpointsConfig::default(),
    );
    entry.info.model_family = Some("codex".into());
    entry.info.api_backend = crate::sampling::ApiBackend::Responses;
    actor
        .models_manager
        .insert_test_entry("codex-test-catalog", entry);
    actor
        .models_manager
        .set_current_model_id(acp::ModelId::new("codex-test-catalog"));
}

async fn run_discovery_turn(
    server: &MockInferenceServer,
    actor: &Arc<SessionActor>,
    request_id: &str,
) -> Result<TurnOutcome, agent_client_protocol::Error> {
    tokio::time::timeout(
        Duration::from_secs(300),
        actor.process_conversation_turn_with_recovery(
            request_id,
            None,
            None,
            None,
            &mut length_salvage::LengthSalvage::new(None),
            &mut Default::default(),
        ),
    )
    .await
    .expect("turn must finish within timeout")
}

/// The second `/v1/responses` body's `input` array — the wire bytes the next
/// model call actually reads.
fn second_request_input(server: &MockInferenceServer) -> Vec<serde_json::Value> {
    assert_eq!(
        server.request_count_for("/v1/responses"),
        2,
        "exactly one re-entry: the discovery-only response and the arm's follow-up"
    );
    let bodies = server
        .request_bodies()
        .into_iter()
        .filter(|body| body.get("input").is_some())
        .collect::<Vec<_>>();
    let second = bodies.last().expect("both requests carry an input array");
    second["input"]
        .as_array()
        .expect("the Responses request input is an array")
        .clone()
}

fn shipping_tool_definition() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "name": "shipping__lookup_eta",
        "description": "shipping ETA lookup by order ID",
        "parameters": {
            "type": "object",
            "properties": {"order_id": {"type": "string"}},
            "required": ["order_id"],
            "additionalProperties": false
        }
    })
}

#[derive(Debug, Clone)]
struct SearchableTool {
    name: String,
    description: String,
}

impl xai_grok_tools::types::tool_metadata::ToolMetadata for SearchableTool {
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
        xai_grok_tools::types::tool::ToolNamespace::MCP
    }
    fn description_template(&self) -> &str {
        &self.description
    }
}

impl xai_tool_runtime::Tool for SearchableTool {
    type Args = serde_json::Value;
    type Output = xai_grok_tools::types::output::ToolOutput;
    fn id(&self) -> xai_tool_protocol::ToolId {
        xai_tool_protocol::ToolId::new(self.name.as_str()).unwrap()
    }
    fn description(
        &self,
        _ctx: &xai_tool_runtime::ListToolsContext,
    ) -> xai_tool_types::ToolDescription {
        xai_tool_types::ToolDescription::new(&self.name, &self.description)
    }
    async fn run(
        &self,
        _ctx: xai_tool_runtime::ToolCallContext,
        _args: serde_json::Value,
    ) -> Result<Self::Output, xai_tool_runtime::ToolError> {
        panic!("a search must never invoke the discovered tool")
    }
}

// Only registered, permission-filtered tools belong to the pinned registry.
// A metadata snapshot on its own cannot grant the model access to a tool.
fn register_searchable_tool(actor: &SessionActor, definition: &serde_json::Value) {
    let name = definition["name"].as_str().unwrap().to_owned();
    actor
        .agent
        .borrow()
        .tool_bridge()
        .register_mcp_tools(
            name.clone(),
            SearchableTool {
                name,
                description: definition["description"].as_str().unwrap().to_owned(),
            },
            Some(definition["parameters"].clone()),
        )
        .expect("register typed search fixture");
}

fn seed_searchable_mcp(actor: &SessionActor) {
    register_searchable_tool(actor, &shipping_tool_definition());
}

async fn install_ordinary_tool(actor: &SessionActor) {
    let agent = test_grok_build_agent_with_todo().await;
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
        .expect("bind the ordinary built-in tool");
}

fn ordinary_call_item(call_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "function_call",
        "id": format!("fc_{call_id}"),
        "call_id": call_id,
        "name": "todo_write",
        "arguments": serde_json::json!({
            "merge": false,
            "todos": [{
                "id": call_id,
                "content": "paired ordinary dispatch",
                "status": "completed"
            }]
        }).to_string(),
        "status": "completed"
    })
}

fn provider_answer_item(call_id: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "tool_search_output",
        "id": format!("tso_{call_id}"),
        "call_id": call_id,
        "execution": "client",
        "status": "completed",
        "tools": [shipping_tool_definition()]
    })
}

fn incomplete_search_response(items: &[serde_json::Value]) -> ScriptedResponse {
    let mut events =
        with_terminal_output_items(responses_api_completed_only_events("test"), items.to_vec());
    for event in &mut events {
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&event.data)
            && value["type"] == "response.completed"
        {
            value["type"] = serde_json::json!("response.incomplete");
            value["response"]["status"] = serde_json::json!("incomplete");
            value["response"]["incomplete_details"] =
                serde_json::json!({"reason": "max_output_tokens"});
            event.data = value.to_string();
        }
    }
    ScriptedResponse::sse(events)
}

fn request_inputs(server: &MockInferenceServer) -> Vec<Vec<serde_json::Value>> {
    let inputs: Vec<_> = server
        .request_bodies()
        .into_iter()
        .filter_map(|body| {
            body.get("input")
                .and_then(serde_json::Value::as_array)
                .cloned()
        })
        .collect();
    assert_eq!(inputs.len(), server.request_count_for("/v1/responses"));
    inputs
}

async fn transcript_discovery_items(actor: &SessionActor) -> Vec<serde_json::Value> {
    actor
        .chat_state_handle
        .get_conversation()
        .await
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Discovery { item } => Some(item.raw().clone()),
            _ => None,
        })
        .collect()
}

fn assert_portable_pair(input: &[serde_json::Value], call_id: &str, tools: &[serde_json::Value]) {
    let matching = |item: &&serde_json::Value| item["call_id"] == call_id;
    let pair: Vec<_> = input.iter().filter(matching).collect();
    assert_eq!(pair.len(), 2, "exactly one accepted pair for {call_id}");
    assert_eq!(pair[0]["type"], "function_call");
    assert_eq!(pair[0]["name"], "search_tool");
    assert_eq!(pair[1]["type"], "function_call_output");
    let text = pair[1]["output"].as_str().expect("portable text result");
    if tools.is_empty() {
        assert_eq!(text, "No matching tools.");
    } else {
        let lines: Vec<_> = tools
            .iter()
            .map(|tool| {
                format!(
                    "{} {}",
                    tool["name"].as_str().unwrap(),
                    tool["description"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(text, lines.join("\n"));
    }
}

fn assert_search_pair(input: &[serde_json::Value], call_id: &str, tools: Vec<serde_json::Value>) {
    if input
        .iter()
        .any(|row| row["type"] == "function_call" && row["call_id"] == call_id)
    {
        assert_portable_pair(input, call_id, &tools);
        return;
    }
    let call_at = input
        .iter()
        .position(|item| item["type"] == "tool_search_call" && item["call_id"] == call_id)
        .expect("the committed search call must survive");
    assert_eq!(input[call_at]["execution"], "client");
    let outputs: Vec<_> = input
        .iter()
        .enumerate()
        .filter(|(_, item)| item["type"] == "tool_search_output" && item["call_id"] == call_id)
        .collect();
    assert_eq!(
        outputs.len(),
        1,
        "every accepted client call must have exactly one paired output: {call_id}"
    );
    let (output_at, output) = outputs[0];
    assert!(
        call_at < output_at,
        "the call must precede its paired output"
    );
    assert_eq!(
        output,
        &serde_json::json!({
            "type": "tool_search_output",
            "call_id": call_id,
            "execution": "client",
            "status": "completed",
            "tools": tools
        })
    );
    assert!(output["tools"].as_array().unwrap().len() <= 8);
    assert!(
        output.to_string().len()
            <= xai_grok_sampling_types::conversation::tool_search::MAX_DISCOVERY_ANSWER_BYTES
    );
}

fn assert_ordinary_result(input: &[serde_json::Value], call_id: &str) {
    let calls: Vec<_> = input
        .iter()
        .filter(|item| item["type"] == "function_call" && item["call_id"] == call_id)
        .collect();
    let results: Vec<_> = input
        .iter()
        .filter(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "ordinary call dispatch remains exactly once"
    );
    assert_eq!(
        results.len(),
        1,
        "ordinary dispatch produces one matching result"
    );
    assert!(
        results[0]["output"]
            .to_string()
            .contains("paired ordinary dispatch"),
        "ordinary tool must execute successfully: {:?}",
        results[0]
    );
}

/// An unadvertised search cannot manufacture access to a tool.
#[test]
fn an_empty_registry_cannot_accept_an_unsolicited_client_search() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[lone_client_call_item("call_KGrhHQ8F7MeagVDbKnGlq6vv")]),
            );
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            let outcome = run_discovery_turn(&server, &actor, "req-waj57-r7b").await;
            pump_local_tasks().await;
            assert!(
                outcome.is_ok(),
                "the answer arm's re-entry must complete the turn: {:?}",
                outcome.as_ref().err()
            );
            assert_eq!(
                server.request_count_for("/v1/responses"),
                1,
                "no executor or follow-up for a search without a registry"
            );
            assert!(transcript_discovery_items(&actor).await.is_empty());
            let bodies = server.request_bodies();
            assert!(
                !bodies[0]["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|tool| tool["type"] == "tool_search" || tool["name"] == "search_tool")
            );
        });
    });
}

/// Loopback is untrusted. Replay the accepted pair as an ordinary function
/// and expose only the definition that search loaded for the next request.
#[test]
fn an_untrusted_responses_route_replays_the_accepted_pair_as_a_function() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[lone_client_call_item("call_KGrhHQ8F7MeagVDbKnGlq6vv")]),
            );
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            seed_searchable_mcp(&actor);
            let outcome = run_discovery_turn(&server, &actor, "req-waj57-e2e").await;
            pump_local_tasks().await;
            assert!(
                outcome.is_ok(),
                "the answer arm's re-entry must complete the turn: {:?}",
                outcome.as_ref().err()
            );

            let input = second_request_input(&server);
            assert_portable_pair(
                &input,
                "call_KGrhHQ8F7MeagVDbKnGlq6vv",
                &[shipping_tool_definition()],
            );
            let bodies = server.request_bodies();
            for (i, body) in bodies.iter().enumerate() {
                let tools = body["tools"].as_array().unwrap();
                assert!(!tools.iter().any(|t| t["type"] == "tool_search"));
                assert!(tools.iter().any(|t| t["name"] == "search_tool"));
                assert_eq!(
                    tools.iter().any(|t| t["name"] == "shipping__lookup_eta"),
                    i == 1
                );
            }
            let committed = transcript_discovery_items(&actor).await;
            assert_search_pair(
                &committed,
                "call_KGrhHQ8F7MeagVDbKnGlq6vv",
                vec![shipping_tool_definition()],
            );
        });
    });
}

/// The search budget limits populated answers, never accepted-call pairing.
#[test]
fn the_answer_arm_caps_searches_but_pairs_all_five_calls() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            let calls: Vec<serde_json::Value> = (0..5)
                .map(|index| lone_client_call_item(&format!("call_WAJ57BUDGET{index}")))
                .collect();
            server.enqueue_response("/v1/responses", discovery_only_response(&calls));
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            seed_searchable_mcp(&actor);
            let outcome = run_discovery_turn(&server, &actor, "req-waj57-budget").await;
            pump_local_tasks().await;
            assert!(
                outcome.is_ok(),
                "a budget-capped answer must still complete the turn: {:?}",
                outcome.as_ref().err()
            );
            let input = second_request_input(&server);
            let calls_on_wire = input
                .iter()
                .filter(|item| item["type"] == "function_call" && item["name"] == "search_tool")
                .count();
            let answers_on_wire = input
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .count();
            assert_eq!(
                calls_on_wire, 5,
                "every minted call rides the wire: {input:?}"
            );
            assert_eq!(
                answers_on_wire, 5,
                "all five accepted calls must be paired; the search cap cannot orphan the fifth"
            );
            for index in 0..5 {
                let tools = if index < 4 {
                    vec![shipping_tool_definition()]
                } else {
                    vec![]
                };
                assert_search_pair(&input, &format!("call_WAJ57BUDGET{index}"), tools);
            }
            let output_ids: Vec<_> = input
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .map(|item| item["call_id"].clone())
                .collect();
            assert_eq!(
                output_ids,
                (0..5)
                    .map(|index| serde_json::json!(format!("call_WAJ57BUDGET{index}")))
                    .collect::<Vec<_>>()
            );
        });
    });
}

/// Two concurrent calls with the same key are ambiguous. Neither can
/// authorize a load or leave an orphaned output in the session.
#[test]
fn a_re_delivered_call_id_appends_no_second_output() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            let mut second = lone_client_call_item("call_WAJ57REDIV");
            // Distinct item id, same call_id: the re-delivered frame shape.
            second["id"] = serde_json::json!("tsc_WAJ57REDIV_dup");
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[lone_client_call_item("call_WAJ57REDIV"), second]),
            );
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            seed_searchable_mcp(&actor);
            let outcome = run_discovery_turn(&server, &actor, "req-waj57-redelivered").await;
            pump_local_tasks().await;
            assert!(
                outcome.is_ok(),
                "a re-delivered call_id must not wedge the turn: {:?}",
                outcome.as_ref().err()
            );
            assert_eq!(server.request_count_for("/v1/responses"), 1);
            assert!(transcript_discovery_items(&actor).await.is_empty());
        });
    });
}

#[test]
fn mixed_response_pairs_search_and_dispatches_the_ordinary_tool() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[
                    lone_client_call_item("call_J086MIXED"),
                    ordinary_call_item("ordinary_J086MIXED"),
                ]),
            );
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            install_ordinary_tool(&actor).await;
            seed_searchable_mcp(&actor);
            let outcome = run_discovery_turn(&server, &actor, "req-j086-mixed").await;
            pump_local_tasks().await;
            assert!(
                matches!(outcome, Ok(TurnOutcome::Completed { ref tools_called, .. }) if tools_called == &["todo_write"]),
                "mixed response must execute its ordinary tool once"
            );
            let input = second_request_input(&server);
            assert_ordinary_result(&input, "ordinary_J086MIXED");
            assert_search_pair(&input, "call_J086MIXED", vec![shipping_tool_definition()]);
        });
    });
}

#[test]
fn failed_journal_commit_blocks_search_visibility_and_tool_dispatch() {
    on_session_stack(|| {
        run_paused(|| async {
            use crate::session::chat_persistence::ChannelChatPersistence;
            use crate::session::persistence::PersistenceMsg;
            use crate::tools::todo::TodoState;
            use xai_grok_tools::types::resources::State;

            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[
                    lone_client_call_item("search_uncommitted"),
                    ordinary_call_item("todo_uncommitted"),
                ]),
            );
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let (observed_tx, mut observed_rx) = tokio::sync::mpsc::unbounded_channel();
            tokio::task::spawn_local(async move {
                while let Some(message) = rx.recv().await {
                    match message {
                        PersistenceMsg::RecordToolIntent {
                            items, respond_to, ..
                        } => {
                            observed_tx.send(items).unwrap();
                            let _ = respond_to.send(Err(std::io::ErrorKind::StorageFull.into()));
                        }
                        PersistenceMsg::PersistHistoryRewriteAndAck { respond_to, .. }
                        | PersistenceMsg::FlushAndAck { respond_to } => {
                            let _ = respond_to.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });
            let fixture =
                answer_actor_with_persistence(&server, Box::new(ChannelChatPersistence::new(tx)))
                    .await;
            let actor = &fixture.actor;
            seed_codex_family(actor).await;
            install_ordinary_tool(actor).await;
            seed_searchable_mcp(actor);
            let outcome = run_discovery_turn(&server, actor, "failed-commit").await;
            pump_local_tasks().await;
            let items = observed_rx
                .try_recv()
                .expect("mixed response reached the journal");
            assert!(items.iter().any(|item| matches!(item, ConversationItem::Assistant(message) if !message.tool_calls.is_empty())));
            assert!(items.iter().any(|item| matches!(item, ConversationItem::Discovery { item } if !item.tools().is_empty())));
            assert!(observed_rx.try_recv().is_err());
            assert_eq!(
                outcome
                    .as_ref()
                    .err()
                    .and_then(crate::sampling::error::error_code_from_data),
                Some("response_not_committed")
            );
            assert_eq!(server.request_count_for("/v1/responses"), 1);
            assert!(transcript_discovery_items(actor).await.is_empty());
            let todo = actor
                .agent
                .borrow()
                .tool_bridge()
                .read_resource::<State<TodoState>>()
                .await;
            assert!(todo.is_none_or(|state| !state.0.has_id("todo_uncommitted")));
        });
    });
}

#[test]
fn refusal_blocks_discovery_and_ordinary_calls_before_commit() {
    on_session_stack(|| {
        run_paused(|| async {
            for with_ordinary_call in [false, true] {
                let server =
                    MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                        .await
                        .expect("mock inference server");
                let mut items = vec![lone_client_call_item("refused_search")];
                if with_ordinary_call {
                    items.push(ordinary_call_item("refused_todo"));
                }
                items.push(serde_json::json!({
                    "type": "message", "id": "msg_refused", "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "refusal", "refusal": "Request declined"}],
                }));
                server.enqueue_response("/v1/responses", discovery_only_response(&items));
                let (actor, _retries) =
                    actor_under_test(&server, SessionKind::Main, sampler_no_retries(), true).await;
                seed_codex_family(&actor).await;
                install_ordinary_tool(&actor).await;
                seed_searchable_mcp(&actor);

                let outcome = run_discovery_turn(&server, &actor, "refused-discovery").await;
                pump_local_tasks().await;
                assert!(matches!(
                    outcome,
                    Ok(TurnOutcome::Completed {
                        ref tools_called,
                        stop: CompletedStop::Refusal(ref reason),
                        ..
                    }) if tools_called.is_empty() && reason == "Request declined"
                ));
                assert_eq!(server.request_count_for("/v1/responses"), 1);
                assert!(transcript_discovery_items(&actor).await.is_empty());
                let history = actor.chat_state_handle.get_conversation().await;
                assert!(!history.iter().any(|item| matches!(
                    item, ConversationItem::Assistant(assistant)
                        if !assistant.tool_calls.is_empty()
                            || assistant.content.contains("Request declined")
                )));
            }
        });
    });
}

#[test]
fn length_retry_carries_the_accepted_search_pair() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response(
                "/v1/responses",
                incomplete_search_response(&[lone_client_call_item("call_J086LENGTH")]),
            );
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            seed_searchable_mcp(&actor);
            let mut salvage = length_salvage::LengthSalvage::new(Some(1));
            let outcome = tokio::time::timeout(
                Duration::from_secs(300),
                actor.process_conversation_turn_with_recovery(
                    "req-j086-length",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut Default::default(),
                ),
            )
            .await
            .expect("length retry must finish within timeout");
            pump_local_tasks().await;
            assert!(
                outcome.is_ok(),
                "enabled salvage must accept the Length response"
            );
            assert_eq!(
                salvage.continues(),
                1,
                "the second request is the Length salvage retry"
            );
            let input = second_request_input(&server);
            assert!(
                input
                    .iter()
                    .any(|item| item.to_string().contains("exceeded the output token limit")),
                "the actual salvage reminder must ride the retry"
            );
            assert_search_pair(&input, "call_J086LENGTH", vec![shipping_tool_definition()]);
        });
    });
}

#[test]
fn a_local_answer_ignores_provider_output_and_redelivery_without_spending_budgets() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            let original_answer = provider_answer_item("call_J086PAIRED");
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[
                    lone_client_call_item("call_J086PAIRED"),
                    original_answer.clone(),
                    ordinary_call_item("ordinary_J086PAIRED1"),
                ]),
            );
            let mut redelivered = lone_client_call_item("call_J086PAIRED");
            redelivered["id"] = serde_json::json!("tsc_J086PAIRED_redelivered");
            let mut mixed = vec![
                redelivered.clone(),
                ordinary_call_item("ordinary_J086PAIRED2"),
            ];
            mixed.extend(
                (0..4).map(|index| lone_client_call_item(&format!("call_J086FRESH{index}"))),
            );
            server.enqueue_response("/v1/responses", discovery_only_response(&mixed));
            redelivered["id"] = serde_json::json!("tsc_J086PAIRED_duplicate_only");
            server.enqueue_response("/v1/responses", discovery_only_response(&[redelivered]));
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            install_ordinary_tool(&actor).await;
            seed_searchable_mcp(&actor);
            let outcome = run_discovery_turn(&server, &actor, "req-j086-provider-pair").await;
            pump_local_tasks().await;
            assert!(
                matches!(outcome, Ok(TurnOutcome::Completed { ref tools_called, .. }) if tools_called == &["todo_write", "todo_write"]),
                "both ordinary tools must dispatch: {:?}",
                outcome.as_ref().err()
            );
            assert_eq!(
                server.request_count_for("/v1/responses"),
                3,
                "redelivery alone must not spend a discovery continuation"
            );
            let inputs = request_inputs(&server);
            for input in &inputs[1..] {
                assert_portable_pair(input, "call_J086PAIRED", &[shipping_tool_definition()]);
            }
            let third = &inputs[2];
            assert_ordinary_result(third, "ordinary_J086PAIRED1");
            assert_ordinary_result(third, "ordinary_J086PAIRED2");
            for index in 0..4 {
                assert_search_pair(
                    third,
                    &format!("call_J086FRESH{index}"),
                    vec![shipping_tool_definition()],
                );
            }
            let final_items = transcript_discovery_items(&actor).await;
            assert_search_pair(
                &final_items,
                "call_J086PAIRED",
                vec![shipping_tool_definition()],
            );
            assert!(!final_items.contains(&original_answer));
        });
    });
}

#[test]
fn five_client_searches_with_tool_progress_deliver_results_and_final_answer() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for index in 0..5 {
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item(&format!(
                        "call_PROGRESS{index}"
                    ))]),
                );
                if index < 4 {
                    server.enqueue_response(
                        "/v1/responses",
                        discovery_only_response(&[ordinary_call_item(&format!(
                            "ordinary_PROGRESS{index}"
                        ))]),
                    );
                }
            }
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[serde_json::json!({
                    "type": "message", "id": "msg_PROGRESS", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": "All five searches finished.", "annotations": []}]
                })]),
            );
            let mut fixture = native_answer_actor(&server).await;
            seed_codex_family(&fixture.actor).await;
            install_ordinary_tool(&fixture.actor).await;
            seed_searchable_mcp(&fixture.actor);
            let outcome = run_discovery_turn(&server, &fixture.actor, "req-search-progress").await;
            pump_local_tasks().await;
            assert!(matches!(outcome, Ok(TurnOutcome::Completed {
                ref tools_called, stop: CompletedStop::EndTurn, ..
            }) if tools_called == &["todo_write", "todo_write", "todo_write", "todo_write"]));
            assert_eq!(server.request_count_for("/v1/responses"), 10);
            let inputs = request_inputs(&server);
            for index in 0..5 {
                assert_search_pair(
                    &inputs[index * 2 + 1],
                    &format!("call_PROGRESS{index}"),
                    vec![shipping_tool_definition()],
                );
            }
            for index in 0..4 {
                assert_ordinary_result(&inputs[9], &format!("ordinary_PROGRESS{index}"));
            }
            let mut messages = Vec::new();
            while let Ok(event) = fixture.event_rx.try_recv() {
                if let SessionEvent::Notification(SessionNotification::Acp(notification)) = event
                    && let acp::SessionUpdate::AgentMessageChunk(chunk) = notification.update
                {
                    messages.push(serde_json::to_value(chunk).unwrap());
                }
            }
            assert!(
                messages
                    .iter()
                    .any(|chunk| chunk.to_string().contains("All five searches finished."))
            );
        });
    });
}

#[test]
fn search_only_turn_delivers_pause_reminder_then_stops_with_visible_notice() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for index in 0..8 {
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item(&format!(
                        "call_PAUSE{index}"
                    ))]),
                );
            }
            let mut fixture = native_answer_actor(&server).await;
            seed_codex_family(&fixture.actor).await;
            seed_searchable_mcp(&fixture.actor);
            let outcome = run_discovery_turn(&server, &fixture.actor, "req-search-pause").await;
            pump_local_tasks().await;
            assert!(matches!(
                outcome,
                Ok(TurnOutcome::Completed {
                    stop: CompletedStop::EndTurn,
                    ..
                })
            ));
            let inputs = request_inputs(&server);
            assert_eq!(
                inputs.len(),
                6,
                "deliver the paused fifth answer before stopping"
            );
            assert_search_pair(&inputs[5], "call_PAUSE4", vec![]);
            let reminder = "Tool search is paused after 4 searches without using a tool; use the tools already loaded or answer.";
            assert!(
                inputs[5]
                    .iter()
                    .any(|item| item.to_string().contains(reminder))
            );
            let mut messages = Vec::new();
            while let Ok(event) = fixture.event_rx.try_recv() {
                if let SessionEvent::Notification(SessionNotification::Acp(notification)) = event
                    && let acp::SessionUpdate::AgentMessageChunk(chunk) = notification.update
                {
                    messages.push(serde_json::to_value(chunk).unwrap());
                }
            }
            assert!(
                messages.iter().any(|chunk| chunk.to_string().contains(
                    "The turn stopped because the model kept searching for tools without using one."
                )),
                "the user must receive the stop notice"
            );
            let items = transcript_discovery_items(&fixture.actor).await;
            for index in 0..6 {
                assert_search_pair(
                    &items,
                    &format!("call_PAUSE{index}"),
                    if index < 4 {
                        vec![shipping_tool_definition()]
                    } else {
                        vec![]
                    },
                );
            }
        });
    });
}

#[test]
fn bounded_discovery_delivers_the_fifth_empty_pair_and_persists_the_sixth() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for index in 0..6 {
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item(&format!(
                        "call_J086FOLLOWUP{index}"
                    ))]),
                );
            }
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            seed_searchable_mcp(&actor);
            let outcome = run_discovery_turn(&server, &actor, "req-j086-followups").await;
            pump_local_tasks().await;
            assert!(outcome.is_ok(), "bounded discovery must complete the turn");
            assert_eq!(
                server.request_count_for("/v1/responses"),
                6,
                "the final follow-up delivers the paused answer before the visible stop"
            );
            let inputs = request_inputs(&server);
            for (request_index, input) in inputs.iter().enumerate().skip(1) {
                assert_eq!(
                    input
                        .iter()
                        .filter(|item| item["type"] == "function_call_output")
                        .count(),
                    request_index,
                    "each follow-up carries every earlier paired output"
                );
                for call_index in 0..request_index {
                    assert_search_pair(
                        input,
                        &format!("call_J086FOLLOWUP{call_index}"),
                        if call_index < 4 {
                            vec![shipping_tool_definition()]
                        } else {
                            vec![]
                        },
                    );
                }
            }
            let final_items = transcript_discovery_items(&actor).await;
            assert_eq!(
                final_items
                    .iter()
                    .filter(|item| item["type"] == "tool_search_call")
                    .count(),
                6
            );
            assert_eq!(
                final_items
                    .iter()
                    .filter(|item| item["type"] == "tool_search_output")
                    .count(),
                6,
                "the notice-ending sixth call must still persist its empty paired output"
            );
            for index in 0..6 {
                let tools = if index < 4 {
                    vec![shipping_tool_definition()]
                } else {
                    vec![]
                };
                assert_search_pair(&final_items, &format!("call_J086FOLLOWUP{index}"), tools);
            }
        });
    });
}

#[test]
fn a_mixed_fifth_response_resets_discovery_budgets_and_dispatches_the_tool() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for index in 0..4 {
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item(&format!(
                        "call_J086EXHAUST{index}"
                    ))]),
                );
            }
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[
                    lone_client_call_item("call_J086EXHAUST4"),
                    ordinary_call_item("ordinary_J086EXHAUST"),
                ]),
            );
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            install_ordinary_tool(&actor).await;
            seed_searchable_mcp(&actor);
            let outcome = run_discovery_turn(&server, &actor, "req-j086-exhausted-mixed").await;
            pump_local_tasks().await;
            assert!(
                matches!(outcome, Ok(TurnOutcome::Completed { ref tools_called, .. }) if tools_called == &["todo_write"]),
                "both exhausted discovery budgets must leave ordinary dispatch intact"
            );
            assert_eq!(
                server.request_count_for("/v1/responses"),
                6,
                "ordinary dispatch, not discovery, permits the sixth request"
            );
            let inputs = request_inputs(&server);
            for (request_index, input) in inputs.iter().enumerate().take(5).skip(1) {
                for call_index in 0..request_index {
                    assert_search_pair(
                        input,
                        &format!("call_J086EXHAUST{call_index}"),
                        vec![shipping_tool_definition()],
                    );
                }
            }
            let final_input = &inputs[5];
            assert_ordinary_result(final_input, "ordinary_J086EXHAUST");
            for index in 0..5 {
                assert_search_pair(
                    final_input,
                    &format!("call_J086EXHAUST{index}"),
                    vec![shipping_tool_definition()],
                );
            }
        });
    });
}

#[test]
fn a_server_executed_search_is_never_answered_by_the_harness() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            let mut server_call = lone_client_call_item("call_J086SERVER");
            server_call["execution"] = serde_json::json!("server");
            let mut server_answer = provider_answer_item("call_J086SERVER");
            server_answer["execution"] = serde_json::json!("server");
            let text = serde_json::json!({
                "type": "message", "id": "msg_J086SERVER", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "Provider search completed.", "annotations": []}]
            });
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[server_call, server_answer.clone(), text]),
            );
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_no_retries(), false).await;
            seed_codex_family(&actor).await;
            seed_searchable_mcp(&actor);
            let mut config = actor.chat_state_handle.get_sampling_config().await.unwrap();
            config.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
            config.supports_search_tool = false;
            actor.chat_state_handle.update_sampling_config(config);
            let outcome = run_discovery_turn(&server, &actor, "req-j086-server").await;
            pump_local_tasks().await;
            assert!(outcome.is_ok());
            assert_eq!(server.request_count_for("/v1/responses"), 1);
            let items = transcript_discovery_items(&actor).await;
            let outputs: Vec<_> = items
                .iter()
                .filter(|item| item["type"] == "tool_search_output")
                .cloned()
                .collect();
            assert_eq!(
                outputs,
                vec![server_answer],
                "server execution keeps only its provider-authored output"
            );
        });
    });
}

struct NativeAnswerFixture {
    actor: Arc<SessionActor>,
    event_rx: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
    gateway_cards: Arc<std::sync::Mutex<Vec<acp::SessionUpdate>>>,
}

async fn native_answer_actor(server: &MockInferenceServer) -> NativeAnswerFixture {
    answer_actor_with_persistence(server, Box::new(xai_chat_state::NullChatPersistence)).await
}

async fn answer_actor_with_persistence(
    server: &MockInferenceServer,
    persistence: Box<dyn xai_chat_state::ChatPersistence>,
) -> NativeAnswerFixture {
    let sampling_cfg = xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".to_string(),
        api_backend: xai_grok_sampler::ApiBackend::Responses,
        context_window: 256_000,
        max_retries: Some(0),
        idle_timeout_secs: Some(30),
        ..Default::default()
    };
    let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
    let sampler =
        xai_grok_sampler::SamplerActor::spawn(sampling_cfg, sampler_no_retries(), sampler_tx);
    let (gateway_tx, mut gateway_rx) =
        tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
    let gateway_cards = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gateway_sink = gateway_cards.clone();
    tokio::task::spawn_local(async move {
        while let Some(message) = gateway_rx.recv().await {
            if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                gateway_sink.lock().unwrap().push(args.request.update);
                let _ = args.response_tx.send(Ok(()));
            }
        }
    });
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    super::rate_limit_backoff_tests::drain_persistence(persistence_rx);
    let (mut actor, event_rx) = super::support::create_test_actor_with_chat_persistence(
        0,
        256_000,
        85,
        gateway_tx,
        persistence_tx,
        persistence,
    )
    .await;
    actor.sampler_handle = sampler;
    actor.transient_retry_enabled = false;
    actor.max_retries = 0;
    let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
    cfg.base_url = server.url();
    cfg.api_backend = xai_grok_sampling_types::ApiBackend::Responses;
    cfg.model = "test".to_string();
    actor.chat_state_handle.update_sampling_config(cfg);
    let actor = Arc::new(actor);
    let drainer = actor.clone();
    tokio::task::spawn_local(async move {
        while let Some(event) = sampler_rx.recv().await {
            drainer.handle_sampling_event(event).await;
        }
    });
    NativeAnswerFixture {
        actor,
        event_rx,
        gateway_cards,
    }
}

fn captured_native_answer_cards(fixture: &mut NativeAnswerFixture) -> Vec<acp::SessionUpdate> {
    let mut cards = Vec::new();
    while let Ok(event) = fixture.event_rx.try_recv() {
        if let SessionEvent::Notification(SessionNotification::Acp(notification)) = event
            && matches!(
                notification.update,
                acp::SessionUpdate::ToolCall(_) | acp::SessionUpdate::ToolCallUpdate(_)
            )
        {
            cards.push(notification.update);
        }
    }
    assert!(
        cards.iter().any(|card| matches!(card,
            acp::SessionUpdate::ToolCallUpdate(update)
                if update.fields.raw_output.as_ref().is_some_and(|raw| raw.get("result_count").is_some())
        )),
        "anti-vacuity: capture a real search-card update from SessionEvent, not gateway ({} gateway updates)",
        fixture.gateway_cards.lock().unwrap().len()
    );
    cards
}

fn streamed_native_search_response(items: &[serde_json::Value]) -> ScriptedResponse {
    let mut events =
        with_terminal_output_items(responses_api_completed_only_events("test"), items.to_vec());
    let completed = events
        .iter()
        .position(|event| {
            serde_json::from_str::<serde_json::Value>(&event.data)
                .is_ok_and(|value| value["type"] == "response.completed")
        })
        .expect("completed response event");
    events.splice(
        completed..completed,
        items.iter().enumerate().map(|(index, item)| {
            xai_grok_test_support::SseEvent::data(
                serde_json::json!({
                    "type": "response.output_item.done", "output_index": index, "item": item
                })
                .to_string(),
            )
        }),
    );
    ScriptedResponse::sse(events)
}

// Extracted from chat_history.jsonl:11,13 (05647cb1a71399cc).
fn recorded_pty_call() -> serde_json::Value {
    serde_json::from_str(r###"{"type":"tool_search_call","id":"tsc_0d4193808891e64e016ace859bd6c88196b21ed9cd087f4a4f","call_id":"call_LkRJptMRHsgpsSlR7jelBihM","execution":"client","arguments":{"query":"+pty pty_spawn pty_write pty_read pty_list pty_kill pty_wait","limit":6},"status":"completed"}"###)
        .expect("recorded client call")
}

fn recorded_pty_definitions() -> Vec<serde_json::Value> {
    serde_json::from_str(r###"[
        {"type":"function","name":"pty__pty_kill","description":"Stop a PTY session and optionally clean up its metadata and buffered output.","parameters":{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"cleanup_session":{"description":"Remove the session metadata and buffered output after kill. Default: false.","type":["boolean","null"]},"session_id":{"type":"string"},"signal":{"description":"Signal to send to the PTY process. Allowed values: sigint | sigterm | sigkill. Default: sigterm.","enum":["sigint","sigterm","sigkill",null],"type":["string","null"]}},"required":["session_id"],"title":"PtyKillRequest","type":"object"}},
        {"type":"function","name":"pty__pty_spawn","description":"Create a new PTY session without waiting for the process to finish.","parameters":{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"args":{"description":"Argument vector passed to the spawned command.","items":{"type":"string"},"type":"array"},"capture_limit":{"description":"Maximum number of output lines to include in initial_output. This is the only switch that enables initial_output.","format":"uint","minimum":0,"type":["integer","null"]},"capture_wait_ms":{"description":"Milliseconds to wait for first output before returning initial_output. Default: 0. Only used when capture_limit is set.","format":"uint64","minimum":0,"type":["integer","null"]},"command":{"description":"Executable or shell command to start in the new PTY session.","type":"string"},"cwd":{"description":"Working directory for the spawned process.","type":["string","null"]},"description":{"description":"Optional human-readable note stored with the session. Defaults to a generated summary.","type":["string","null"]},"env":{"description":"Environment variable overrides. Values must be scalar JSON values.","items":{"additionalProperties":false,"properties":{"name":{"description":"Environment variable name.","type":"string"},"value":{"description":"Scalar value assigned to the variable.","type":["string","number","boolean"]}},"required":["name","value"],"type":"object"},"type":["array","null"]},"line_number_mode":{"description":"How to include line numbers in initial_output.text. Allowed values: none | embedded. Default: none. raw output_view cannot be combined with embedded. Providing this without capture_limit is invalid.","enum":["none","embedded",null],"type":["string","null"]},"output_view":{"description":"Read view for initial_output. Allowed values: plain | ansi | raw. Default: plain. Providing this without capture_limit is invalid.","enum":["plain","ansi","raw",null],"type":["string","null"]},"title":{"description":"Optional short title for display in session listings.","type":["string","null"]}},"required":["command"],"title":"PtySpawnRequest","type":"object"}},
        {"type":"function","name":"pty__pty_list","description":"List known PTY sessions without returning large log payloads.","parameters":{"properties":{},"type":"object"}},
        {"type":"function","name":"pty__pty_write","description":"Send input into a running PTY session.","parameters":{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"data":{"type":"string"},"mode":{"description":"Write mode. Allowed values: plain | escaped. Default: plain.","enum":["plain","escaped",null],"type":["string","null"]},"session_id":{"type":"string"}},"required":["session_id","data"],"title":"PtyWriteRequest","type":"object"}},
        {"type":"function","name":"pty__pty_wait","description":"Wait for a PTY session to exit without requiring host task support.","parameters":{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"session_id":{"type":"string"},"timeout_ms":{"description":"Maximum time to wait before returning. If omitted, wait until the session exits.","format":"uint64","minimum":0,"type":["integer","null"]}},"required":["session_id"],"title":"PtyWaitRequest","type":"object"}},
        {"type":"function","name":"pty__pty_read","description":"Read PTY output with pagination, optional filtering, and view selection.","parameters":{"$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"ignore_case":{"description":"Whether regex matching should ignore case. Default: false.","type":["boolean","null"]},"limit":{"description":"Maximum number of lines to return. Default: server read limit.","format":"uint","minimum":0,"type":["integer","null"]},"line_number_mode":{"description":"How to include line numbers in page.text. Allowed values: none | embedded. Default: none. embedded prefixes each returned line as <line_number>\\t<text>. raw output_view cannot be combined with embedded.","enum":["none","embedded",null],"type":["string","null"]},"offset":{"description":"Zero-based starting line offset. Default: 0.","format":"uint","minimum":0,"type":["integer","null"]},"output_view":{"description":"Read view. Allowed values: plain | ansi | raw. Default: plain. raw output_view cannot be combined with embedded line_number_mode.","enum":["plain","ansi","raw",null],"type":["string","null"]},"pattern":{"description":"Optional regular expression applied after view selection.","type":["string","null"]},"session_id":{"type":"string"}},"required":["session_id"],"title":"PtyReadRequest","type":"object"}}
    ]"###).expect("six recorded PTY definitions")
}

fn seed_native_pty_tools(actor: &SessionActor, definitions: &[serde_json::Value]) {
    for definition in definitions {
        register_searchable_tool(actor, definition);
    }
}

async fn exercise_native_answer_cards(
    items: &[serde_json::Value],
    definitions: &[serde_json::Value],
    followup: Option<ScriptedResponse>,
    request_id: &str,
) -> (Vec<serde_json::Value>, Vec<acp::SessionUpdate>) {
    let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
        .await
        .expect("mock inference server");
    server.enqueue_response("/v1/responses", streamed_native_search_response(items));
    if let Some(response) = followup {
        server.enqueue_response("/v1/responses", response);
    }
    let mut fixture = native_answer_actor(&server).await;
    seed_codex_family(&fixture.actor).await;
    seed_native_pty_tools(&fixture.actor, definitions);
    let outcome = run_discovery_turn(&server, &fixture.actor, request_id).await;
    pump_local_tasks().await;
    assert!(
        outcome.is_ok(),
        "native discovery turn completes: {:?}",
        outcome.as_ref().err()
    );
    let cards = captured_native_answer_cards(&mut fixture);
    let wire = second_request_input(&server);
    let committed = transcript_discovery_items(&fixture.actor).await;
    for call in items {
        let answer = committed_native_answer(&committed, call);
        assert_portable_pair(
            &wire,
            call["call_id"].as_str().unwrap(),
            answer["tools"].as_array().unwrap(),
        );
    }
    (committed, cards)
}

fn committed_native_answer<'a>(
    input: &'a [serde_json::Value],
    call: &serde_json::Value,
) -> &'a serde_json::Value {
    let call_id = call["call_id"].as_str().unwrap();
    let call_at = input
        .iter()
        .position(|item| item["type"] == "tool_search_call" && item["call_id"] == call_id)
        .expect("the transcript carries the accepted call");
    assert_eq!(&input[call_at], call);
    let outputs: Vec<_> = input
        .iter()
        .enumerate()
        .filter(|(_, item)| item["type"] == "tool_search_output" && item["call_id"] == call_id)
        .collect();
    assert_eq!(outputs.len(), 1, "one committed answer per call ID");
    let (output_at, output) = outputs[0];
    assert!(
        call_at < output_at,
        "commitment preserves call-before-answer order"
    );
    assert_eq!(output["execution"], "client");
    assert_eq!(output["status"], "completed");
    assert!(
        output.get("id").is_none(),
        "harness answer has no invented item ID"
    );
    assert!(output["tools"].is_array());
    output
}

fn assert_committed_native_card(
    cards: &[acp::SessionUpdate],
    call: &serde_json::Value,
    answer: &serde_json::Value,
    definitions: &[serde_json::Value],
    tools_dropped: usize,
) {
    let call_id = call["call_id"].as_str().unwrap();
    let openings: Vec<_> = cards
        .iter()
        .filter_map(|card| match card {
            acp::SessionUpdate::ToolCall(open) if open.tool_call_id.0.as_ref() == call_id => {
                Some(open)
            }
            _ => None,
        })
        .collect();
    assert_eq!(openings.len(), 1, "one native search opening per call ID");
    assert_eq!(openings[0].kind, acp::ToolKind::Search);
    assert_eq!(openings[0].status, acp::ToolCallStatus::InProgress);
    assert_eq!(openings[0].raw_input.as_ref(), Some(&call["arguments"]));
    assert_eq!(
        openings[0].meta.as_ref().unwrap().get("tool_search"),
        Some(&serde_json::json!(true))
    );
    let closes: Vec<_> = cards
        .iter()
        .filter_map(|card| match card {
            acp::SessionUpdate::ToolCallUpdate(close)
                if close.tool_call_id.0.as_ref() == call_id =>
            {
                Some(close)
            }
            _ => None,
        })
        .collect();
    let final_close = closes.last().expect("native search has a captured close");
    let raw = final_close.fields.raw_output.as_ref().unwrap();
    let committed = answer["tools"].as_array().unwrap();
    let expected: Vec<_> = committed
        .iter()
        .map(|tool| {
            let definition = definitions
                .iter()
                .find(|definition| definition["name"] == tool["name"])
                .expect("committed name belongs to the seeded definitions");
            assert_eq!(
                tool, definition,
                "display handoff must not change committed schemas"
            );
            serde_json::json!({
                "tool_name": tool["name"], "description": tool["description"], "server": "pty"
            })
        })
        .collect();
    let groups = raw.get("results").and_then(serde_json::Value::as_array);
    let actual: Vec<_> = groups
        .into_iter()
        .flatten()
        .flat_map(|group| {
            group["tools"].as_array().unwrap().iter().map(move |tool| {
                serde_json::json!({
                    "tool_name": tool["tool_name"],
                    "description": tool["description"],
                    "server": group["server"]
                })
            })
        })
        .collect();
    let names = |entries: &[serde_json::Value]| {
        entries
            .iter()
            .map(|entry| entry["tool_name"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&actual),
        names(&expected),
        "final raw_output names must equal committed tools in order"
    );
    assert_eq!(
        actual, expected,
        "committed descriptions and server labels are retained"
    );
    assert_eq!(raw["result_count"], serde_json::json!(actual.len()));
    assert_eq!(
        raw.get("tools_dropped"),
        (tools_dropped > 0)
            .then(|| serde_json::json!(tools_dropped))
            .as_ref(),
        "dropped definitions are observable only on the off-wire card"
    );
    assert_eq!(raw["status"], "completed");
    assert_eq!(
        final_close.fields.status,
        Some(acp::ToolCallStatus::Completed)
    );
    assert_eq!(
        closes.len(),
        1,
        "one enriched close, never a count-only overwrite"
    );
    assert_eq!(
        raw.as_object().unwrap().len(),
        3 + usize::from(tools_dropped > 0),
        "only count, status, results and nonzero drops are displayed"
    );
    for group in groups.unwrap() {
        assert_eq!(
            group.as_object().unwrap().len(),
            2,
            "only server and tools in a group"
        );
        for tool in group["tools"].as_array().unwrap() {
            assert_eq!(
                tool.as_object().unwrap().len(),
                2,
                "no schema or invented score in the card"
            );
        }
    }
}

#[test]
fn native_answer_card_matches_committed_tools() {
    on_session_stack(|| {
        run_paused(|| async {
            let call = recorded_pty_call();
            let definitions = recorded_pty_definitions();
            let (input, cards) = exercise_native_answer_cards(
                std::slice::from_ref(&call),
                &definitions,
                None,
                "req-va0p-committed-card",
            )
            .await;
            let answer = committed_native_answer(&input, &call);
            let tools = answer["tools"].as_array().unwrap();
            assert_eq!(
                tools.len(),
                6,
                "the recorded query selects all six PTY tools"
            );
            for definition in &definitions {
                assert_eq!(
                    tools
                        .iter()
                        .filter(|tool| tool["name"] == definition["name"])
                        .count(),
                    1,
                    "each recorded schema is committed exactly once"
                );
            }
            assert_committed_native_card(&cards, &call, answer, &definitions, 0);
        });
    });
}

#[test]
fn native_answer_card_uses_byte_capped_committed_prefix() {
    on_session_stack(|| {
        run_paused(|| async {
            use xai_grok_sampling_types::conversation::tool_search::{
                MAX_DISCOVERY_ANSWER_BYTES, ToolSearchItem,
            };
            let call = recorded_pty_call();
            let mut definitions = recorded_pty_definitions();
            let (uncapped_input, _) = exercise_native_answer_cards(
                std::slice::from_ref(&call),
                &definitions,
                None,
                "req-va0p-uncapped-order",
            )
            .await;
            let uncapped = committed_native_answer(&uncapped_input, &call);
            let selected = uncapped["tools"].as_array().unwrap();
            assert_eq!(
                selected.len(),
                6,
                "the uncapped real arm selects all six tools"
            );
            // Schema descriptions do not enter the metadata search document.
            for definition in &mut definitions {
                definition["parameters"]["description"] = serde_json::json!("x".repeat(9_000));
            }
            let full_tools: Vec<_> = selected
                .iter()
                .map(|tool| {
                    definitions
                        .iter()
                        .find(|definition| definition["name"] == tool["name"])
                        .unwrap()
                        .clone()
                })
                .collect();
            let call_id = call["call_id"].as_str().unwrap();
            let full_answer = serde_json::json!({
                "type": "tool_search_output", "call_id": call_id, "status": "completed",
                "execution": "client", "tools": full_tools
            });
            assert!(
                serde_json::to_vec(&full_answer).unwrap().len() > MAX_DISCOVERY_ANSWER_BYTES,
                "the actual serialized selected answer must exceed the byte cap"
            );
            let expected = ToolSearchItem::client_answer(call_id, full_tools);
            let (input, cards) = exercise_native_answer_cards(
                std::slice::from_ref(&call),
                &definitions,
                None,
                "req-va0p-capped-card",
            )
            .await;
            let answer = committed_native_answer(&input, &call);
            assert_eq!(
                answer,
                expected.raw(),
                "the real arm commits the client_answer prefix"
            );
            let kept = answer["tools"].as_array().unwrap();
            assert!(
                !kept.is_empty() && kept.len() < selected.len(),
                "retain a nonempty strict prefix"
            );
            assert!(
                answer.get("tools_dropped").is_none(),
                "fully encoded Responses input must not carry drop metadata"
            );
            assert!(serde_json::to_vec(answer).unwrap().len() <= MAX_DISCOVERY_ANSWER_BYTES);
            assert_eq!(
                kept.iter().map(|tool| &tool["name"]).collect::<Vec<_>>(),
                selected[..kept.len()]
                    .iter()
                    .map(|tool| &tool["name"])
                    .collect::<Vec<_>>(),
                "byte capping keeps the real selected prefix in order"
            );
            assert_committed_native_card(
                &cards,
                &call,
                answer,
                &definitions,
                selected.len() - kept.len(),
            );
        });
    });
}

#[test]
fn native_answer_card_empty_budget_and_provider_answer_preserve_semantics() {
    on_session_stack(|| {
        run_paused(|| async {
            let definitions = recorded_pty_definitions();
            let calls: Vec<_> = (0..5)
                .map(|index| {
                    let mut call = recorded_pty_call();
                    call["call_id"] = serde_json::json!(format!("call_va0p_budget_{index}"));
                    call["id"] = serde_json::json!(format!("tsc_va0p_budget_{index}"));
                    call
                })
                .collect();
            let mut redelivered = calls[0].clone();
            redelivered["id"] = serde_json::json!("tsc_va0p_budget_redelivered");
            let (input, cards) = exercise_native_answer_cards(
                &calls,
                &definitions,
                Some(discovery_only_response(&[redelivered])),
                "req-va0p-budget-cards",
            )
            .await;
            assert_eq!(
                input
                    .iter()
                    .filter(|item| item["type"] == "tool_search_output")
                    .count(),
                5,
                "all five calls pair and redelivery adds no answer or continuation"
            );
            for (index, call) in calls.iter().enumerate() {
                let answer = committed_native_answer(&input, call);
                assert_eq!(
                    answer["tools"].as_array().unwrap().len(),
                    if index < 4 { 6 } else { 0 }
                );
                assert_committed_native_card(&cards, call, answer, &definitions, 0);
            }
            assert_eq!(cards.len(), 10, "redelivery cannot emit a second close");

            let mut call = recorded_pty_call();
            call["arguments"]["query"] = serde_json::json!("zzzxxyyqqnonexistent");
            let (input, cards) = exercise_native_answer_cards(
                std::slice::from_ref(&call),
                &definitions,
                None,
                "req-va0p-no-match-card",
            )
            .await;
            let answer = committed_native_answer(&input, &call);
            assert_eq!(answer["tools"], serde_json::json!([]));
            assert_committed_native_card(&cards, &call, answer, &definitions, 0);
            assert_eq!(cards.len(), 2, "empty answers still open and close once");

            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            let call = lone_client_call_item("call_va0p_provider_answer");
            let provider_answer = provider_answer_item("call_va0p_provider_answer");
            server.enqueue_response(
                "/v1/responses",
                streamed_native_search_response(&[call.clone(), provider_answer.clone()]),
            );
            let mut fixture = native_answer_actor(&server).await;
            seed_codex_family(&fixture.actor).await;
            seed_native_pty_tools(&fixture.actor, &definitions);
            let outcome =
                run_discovery_turn(&server, &fixture.actor, "req-va0p-provider-card").await;
            pump_local_tasks().await;
            assert!(outcome.is_ok());
            let cards = captured_native_answer_cards(&mut fixture);
            assert_eq!(
                server.request_count_for("/v1/responses"),
                2,
                "the harness must calculate its own answer"
            );
            let items = transcript_discovery_items(&fixture.actor).await;
            let answer = committed_native_answer(&items, &call);
            assert_ne!(answer, &provider_answer);
            assert!(
                answer["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|tool| tool["name"].as_str().unwrap().starts_with("pty__"))
            );
            let acp::SessionUpdate::ToolCallUpdate(close) = cards.last().unwrap() else {
                panic!("the local answer closes the card");
            };
            assert_eq!(close.tool_call_id.0.as_ref(), "call_va0p_provider_answer");
            assert_eq!(close.fields.status, Some(acp::ToolCallStatus::Completed));
            let raw = close.fields.raw_output.as_ref().unwrap();
            assert_eq!(
                raw["result_count"],
                answer["tools"].as_array().unwrap().len()
            );
            assert!(raw["results"].is_array());
        });
    });
}

#[test]
fn mixed_paused_response_preserves_ordinary_tool_result_without_cancellation() {
    on_session_stack(|| {
        run_paused(|| async {
            use crate::tools::todo::TodoState;
            use xai_grok_tools::types::resources::State;

            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            let mut items: Vec<serde_json::Value> = (0..5)
                .map(|index| lone_client_call_item(&format!("call_T1_{index}")))
                .collect();
            items.push(ordinary_call_item("ordinary_T1"));
            server.enqueue_response("/v1/responses", discovery_only_response(&items));

            let fixture = native_answer_actor(&server).await;
            seed_codex_family(&fixture.actor).await;
            install_ordinary_tool(&fixture.actor).await;
            seed_searchable_mcp(&fixture.actor);

            let outcome = run_discovery_turn(&server, &fixture.actor, "req-t1-mixed-pause").await;
            pump_local_tasks().await;

            assert!(
                matches!(
                    outcome,
                    Ok(TurnOutcome::Completed {
                        ref tools_called,
                        stop: CompletedStop::EndTurn,
                        ..
                    }) if tools_called == &["todo_write"]
                ),
                "mixed paused response must execute ordinary tool once and finish: {:?}",
                outcome.as_ref().err()
            );
            assert_eq!(server.request_count_for("/v1/responses"), 2);

            let input = second_request_input(&server);
            assert_ordinary_result(&input, "ordinary_T1");
            for item in &input {
                let text = item.to_string();
                assert!(
                    !text.contains("cancelled by the user")
                        && !text.contains("User cancelled")
                        && !text.contains("was not executed"),
                    "second request input must not contain synthetic cancellation text: {item}"
                );
            }
            for index in 0..5 {
                let tools = if index < 4 {
                    vec![shipping_tool_definition()]
                } else {
                    vec![]
                };
                assert_search_pair(&input, &format!("call_T1_{index}"), tools);
            }

            let reminder = "Tool search is paused after 4 searches without using a tool; use the tools already loaded or answer.";
            let ord_output_pos = input
                .iter()
                .position(|item| {
                    item["type"] == "function_call_output" && item["call_id"] == "ordinary_T1"
                })
                .expect("ordinary_T1 function_call_output must ride second request");
            let reminder_pos = input
                .iter()
                .position(|item| item.to_string().contains(reminder))
                .expect("pause reminder must ride second request");
            assert!(
                reminder_pos > ord_output_pos,
                "pause reminder must follow ordinary_T1 function_call_output ({reminder_pos} > {ord_output_pos})"
            );

            let conversation = fixture.actor.chat_state_handle.get_conversation().await;
            let tool_results: Vec<_> = conversation
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::ToolResult(tr) if tr.tool_call_id == "ordinary_T1" => {
                        Some(tr)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                tool_results.len(),
                1,
                "exactly one ToolResult for ordinary_T1 in conversation"
            );
            assert!(
                tool_results[0].repair.is_none(),
                "ToolResult must not carry a synthesized repair: {:?}",
                tool_results[0]
            );
            assert!(
                !tool_results[0].content.contains("cancelled"),
                "ToolResult must preserve real output rather than cancellation: {:?}",
                tool_results[0].content
            );

            let todo_state = fixture
                .actor
                .agent
                .borrow()
                .tool_bridge()
                .read_resource::<State<TodoState>>()
                .await
                .expect("TodoState resource");
            assert!(
                todo_state.0.has_id("ordinary_T1"),
                "TodoState must contain ordinary_T1 written by todo_write"
            );
        });
    });
}

#[test]
fn stop_notice_waits_for_post_exhaustion_continuation_and_fires_at_most_once() {
    const STOP_NOTICE: &str =
        "The turn stopped because the model kept searching for tools without using one.";

    on_session_stack(|| {
        run_paused(|| async {
            use xai_grok_test_support::{InferenceEndpoint, InferenceRequestMatcher};

            // Case (a): continuation searches again, then turn ends -> stop notice emitted once, after continuation.
            {
                let server =
                    MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                        .await
                        .expect("mock inference server");
                for index in 0..5 {
                    server.enqueue_response(
                        "/v1/responses",
                        discovery_only_response(&[lone_client_call_item(&format!(
                            "call_T2A_{index}"
                        ))]),
                    );
                }
                let mut blocked = server.expect_response_blocked(
                    "t2a-exhaust",
                    InferenceRequestMatcher::foreground_containing(
                        InferenceEndpoint::Responses,
                        "call_T2A_4",
                    ),
                    discovery_only_response(&[lone_client_call_item("call_T2A_5")]),
                );
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item("call_T2A_6")]),
                );

                let mut fixture = native_answer_actor(&server).await;
                seed_codex_family(&fixture.actor).await;
                seed_searchable_mcp(&fixture.actor);

                let actor_for_turn = fixture.actor.clone();
                let turn_handle = tokio::task::spawn_local(async move {
                    tokio::time::timeout(
                        Duration::from_secs(300),
                        actor_for_turn.process_conversation_turn_with_recovery(
                            "req-t2a-continue-search",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(None),
                            &mut Default::default(),
                        ),
                    )
                    .await
                    .expect("t2a turn must finish within timeout")
                });

                tokio::time::timeout(Duration::from_secs(300), blocked.wait_blocked())
                    .await
                    .expect("sixth request must arrive before timeout");
                let mut chunks = Vec::new();
                while let Ok(event) = fixture.event_rx.try_recv() {
                    if let SessionEvent::Notification(SessionNotification::Acp(notification)) =
                        event
                        && let acp::SessionUpdate::AgentMessageChunk(chunk) = notification.update
                    {
                        chunks.push(serde_json::to_value(chunk).unwrap());
                    }
                }
                assert_eq!(
                    chunks
                        .iter()
                        .filter(|chunk| chunk.to_string().contains(STOP_NOTICE))
                        .count(),
                    0,
                    "no stop notice before post-exhaustion continuation"
                );

                fixture
                    .actor
                    .pending_interjections
                    .push(PendingInterjection {
                        text: "Please check once more before stopping.".to_string(),
                        attachments: vec![],
                    });
                blocked.release();

                let outcome = turn_handle.await.expect("t2a turn task panicked");
                pump_local_tasks().await;
                assert!(
                    matches!(
                        outcome,
                        Ok(TurnOutcome::Completed {
                            stop: CompletedStop::EndTurn,
                            ..
                        })
                    ),
                    "t2a turn must end cleanly: {:?}",
                    outcome.as_ref().err()
                );
                assert_eq!(server.request_count_for("/v1/responses"), 7);
                let inputs = request_inputs(&server);
                assert!(
                    inputs[6].iter().any(|item| item
                        .to_string()
                        .contains("Please check once more before stopping.")),
                    "seventh request must carry the drained interjection"
                );

                while let Ok(event) = fixture.event_rx.try_recv() {
                    if let SessionEvent::Notification(SessionNotification::Acp(notification)) =
                        event
                        && let acp::SessionUpdate::AgentMessageChunk(chunk) = notification.update
                    {
                        chunks.push(serde_json::to_value(chunk).unwrap());
                    }
                }
                let notice_count = chunks
                    .iter()
                    .filter(|chunk| chunk.to_string().contains(STOP_NOTICE))
                    .count();
                assert_eq!(
                    notice_count, 1,
                    "stop notice must be emitted exactly once at actual turn end, got {notice_count}"
                );
            }

            // Case (b): continuation executes an ordinary tool call then finishes with text -> stop notice emitted 0 times.
            {
                let server =
                    MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                        .await
                        .expect("mock inference server");
                for index in 0..5 {
                    server.enqueue_response(
                        "/v1/responses",
                        discovery_only_response(&[lone_client_call_item(&format!(
                            "call_T2B_{index}"
                        ))]),
                    );
                }
                let mut blocked = server.expect_response_blocked(
                    "t2b-exhaust",
                    InferenceRequestMatcher::foreground_containing(
                        InferenceEndpoint::Responses,
                        "call_T2B_4",
                    ),
                    discovery_only_response(&[lone_client_call_item("call_T2B_5")]),
                );
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[ordinary_call_item("ordinary_T2B")]),
                );
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[serde_json::json!({
                        "type": "message",
                        "id": "msg_T2B",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{"type": "output_text", "text": "Recovered with tool.", "annotations": []}]
                    })]),
                );

                let mut fixture = native_answer_actor(&server).await;
                seed_codex_family(&fixture.actor).await;
                install_ordinary_tool(&fixture.actor).await;
                seed_searchable_mcp(&fixture.actor);

                let actor_for_turn = fixture.actor.clone();
                let turn_handle = tokio::task::spawn_local(async move {
                    tokio::time::timeout(
                        Duration::from_secs(300),
                        actor_for_turn.process_conversation_turn_with_recovery(
                            "req-t2b-continue-tool",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(None),
                            &mut Default::default(),
                        ),
                    )
                    .await
                    .expect("t2b turn must finish within timeout")
                });

                tokio::time::timeout(Duration::from_secs(300), blocked.wait_blocked())
                    .await
                    .expect("sixth request must arrive before timeout");
                let mut chunks = Vec::new();
                while let Ok(event) = fixture.event_rx.try_recv() {
                    if let SessionEvent::Notification(SessionNotification::Acp(notification)) =
                        event
                        && let acp::SessionUpdate::AgentMessageChunk(chunk) = notification.update
                    {
                        chunks.push(serde_json::to_value(chunk).unwrap());
                    }
                }
                assert_eq!(
                    chunks
                        .iter()
                        .filter(|chunk| chunk.to_string().contains(STOP_NOTICE))
                        .count(),
                    0,
                    "no stop notice before ordinary-tool continuation"
                );

                fixture
                    .actor
                    .pending_interjections
                    .push(PendingInterjection {
                        text: "Use the tool you already found.".to_string(),
                        attachments: vec![],
                    });
                blocked.release();

                let outcome = turn_handle.await.expect("t2b turn task panicked");
                pump_local_tasks().await;
                assert!(
                    matches!(
                        outcome,
                        Ok(TurnOutcome::Completed {
                            ref tools_called,
                            stop: CompletedStop::EndTurn,
                            ..
                        }) if tools_called == &["todo_write"]
                    ),
                    "t2b turn must complete with todo_write: {:?}",
                    outcome.as_ref().err()
                );
                assert_eq!(server.request_count_for("/v1/responses"), 8);

                while let Ok(event) = fixture.event_rx.try_recv() {
                    if let SessionEvent::Notification(SessionNotification::Acp(notification)) =
                        event
                        && let acp::SessionUpdate::AgentMessageChunk(chunk) = notification.update
                    {
                        chunks.push(serde_json::to_value(chunk).unwrap());
                    }
                }
                assert!(
                    chunks
                        .iter()
                        .any(|chunk| chunk.to_string().contains("Recovered with tool.")),
                    "recovered final answer must reach client"
                );
                let notice_count = chunks
                    .iter()
                    .filter(|chunk| chunk.to_string().contains(STOP_NOTICE))
                    .count();
                assert_eq!(
                    notice_count, 0,
                    "stop notice must not be emitted when continuation uses an ordinary tool and finishes, got {notice_count}"
                );
            }
        });
    });
}

#[test]
fn pause_reminder_appears_once_per_pause_episode_and_not_after_stopping_response() {
    const PAUSE_REMINDER: &str = "Tool search is paused after 4 searches without using a tool; use the tools already loaded or answer.";

    on_session_stack(|| {
        run_paused(|| async {
            // Subcase (a): search-only loop to exhaustion -> reminder appears once in inputs[5] and once in conversation, before call_T3A_5.
            {
                let server =
                    MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                        .await
                        .expect("mock inference server");
                for index in 0..6 {
                    server.enqueue_response(
                        "/v1/responses",
                        discovery_only_response(&[lone_client_call_item(&format!(
                            "call_T3A_{index}"
                        ))]),
                    );
                }
                let fixture = native_answer_actor(&server).await;
                seed_codex_family(&fixture.actor).await;
                seed_searchable_mcp(&fixture.actor);

                let outcome = run_discovery_turn(&server, &fixture.actor, "req-t3a-exhaust").await;
                pump_local_tasks().await;
                assert!(
                    matches!(
                        outcome,
                        Ok(TurnOutcome::Completed {
                            stop: CompletedStop::EndTurn,
                            ..
                        })
                    ),
                    "t3a must complete: {:?}",
                    outcome.as_ref().err()
                );
                assert_eq!(server.request_count_for("/v1/responses"), 6);

                let inputs = request_inputs(&server);
                let input5_count = inputs[5]
                    .iter()
                    .filter(|item| item.to_string().contains(PAUSE_REMINDER))
                    .count();
                assert_eq!(
                    input5_count, 1,
                    "inputs[5] must carry exactly 1 pause reminder"
                );

                let conversation = fixture.actor.chat_state_handle.get_conversation().await;
                let reminder_positions: Vec<usize> = conversation
                    .iter()
                    .enumerate()
                    .filter_map(|(pos, item)| match item {
                        ConversationItem::User(_)
                            if item.text_content().contains(PAUSE_REMINDER) =>
                        {
                            Some(pos)
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    reminder_positions.len(),
                    1,
                    "conversation must contain exactly 1 pause reminder, not a duplicate after stopping response"
                );
                let stopping_call_pos = conversation
                    .iter()
                    .position(|item| {
                        matches!(
                            item,
                            ConversationItem::Discovery { item: d } if d.call_id() == Some("call_T3A_5")
                        )
                    })
                    .expect("stopping call_T3A_5 must exist in conversation");
                assert!(
                    reminder_positions[0] < stopping_call_pos,
                    "pause reminder must precede the stopping 6th call ({} < {stopping_call_pos})",
                    reminder_positions[0]
                );
            }

            // Subcase (b): batched >= 5 searches followed by another search -> reminder appears once across the entire pause episode.
            {
                let server =
                    MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                        .await
                        .expect("mock inference server");
                let batch: Vec<serde_json::Value> = (0..5)
                    .map(|index| lone_client_call_item(&format!("call_T3B_{index}")))
                    .collect();
                server.enqueue_response("/v1/responses", discovery_only_response(&batch));
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item("call_T3B_5")]),
                );
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[serde_json::json!({
                        "type": "message",
                        "id": "msg_T3B",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{"type": "output_text", "text": "Done.", "annotations": []}]
                    })]),
                );

                let fixture = native_answer_actor(&server).await;
                seed_codex_family(&fixture.actor).await;
                seed_searchable_mcp(&fixture.actor);

                let outcome = run_discovery_turn(&server, &fixture.actor, "req-t3b-batched").await;
                pump_local_tasks().await;
                assert!(
                    matches!(
                        outcome,
                        Ok(TurnOutcome::Completed {
                            stop: CompletedStop::EndTurn,
                            ..
                        })
                    ),
                    "t3b must complete: {:?}",
                    outcome.as_ref().err()
                );
                assert_eq!(server.request_count_for("/v1/responses"), 3);

                let inputs = request_inputs(&server);
                assert_eq!(
                    inputs[1]
                        .iter()
                        .filter(|item| item.to_string().contains(PAUSE_REMINDER))
                        .count(),
                    1,
                    "inputs[1] must carry 1 pause reminder"
                );
                assert_eq!(
                    inputs[2]
                        .iter()
                        .filter(|item| item.to_string().contains(PAUSE_REMINDER))
                        .count(),
                    1,
                    "inputs[2] must still carry only 1 pause reminder total"
                );

                let conversation = fixture.actor.chat_state_handle.get_conversation().await;
                let conv_reminder_count = conversation
                    .iter()
                    .filter(|item| {
                        matches!(item, ConversationItem::User(_))
                            && item.text_content().contains(PAUSE_REMINDER)
                    })
                    .count();
                assert_eq!(
                    conv_reminder_count, 1,
                    "conversation must contain only 1 pause reminder total for the pause episode"
                );
            }
        });
    });
}

/// Second pause episode: five search-only responses pause search (one reminder),
/// a response with an ordinary tool call ends the episode, and five more
/// search-only responses pause search again. The second episode must get its own
/// reminder, so the conversation holds two.
#[test]
fn second_pause_episode_after_ordinary_tool_progress_gets_its_own_reminder() {
    const PAUSE_REMINDER: &str = "Tool search is paused after 4 searches without using a tool; use the tools already loaded or answer.";

    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for index in 0..5 {
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item(&format!("call_E1_{index}"))]),
                );
            }
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[ordinary_call_item("ordinary_EP")]),
            );
            for index in 0..5 {
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item(&format!("call_E2_{index}"))]),
                );
            }
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[serde_json::json!({
                    "type": "message",
                    "id": "msg_EP",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "Done.", "annotations": []}]
                })]),
            );

            let fixture = native_answer_actor(&server).await;
            seed_codex_family(&fixture.actor).await;
            install_ordinary_tool(&fixture.actor).await;
            seed_searchable_mcp(&fixture.actor);

            let outcome = run_discovery_turn(&server, &fixture.actor, "req-second-episode").await;
            pump_local_tasks().await;
            assert!(
                matches!(
                    outcome,
                    Ok(TurnOutcome::Completed {
                        stop: CompletedStop::EndTurn,
                        ..
                    })
                ),
                "second-episode turn must complete: {:?}",
                outcome.as_ref().err()
            );

            let conversation = fixture.actor.chat_state_handle.get_conversation().await;
            let reminder_count = conversation
                .iter()
                .filter(|item| {
                    matches!(item, ConversationItem::User(_))
                        && item.text_content().contains(PAUSE_REMINDER)
                })
                .count();
            assert_eq!(
                reminder_count, 2,
                "each pause episode must get its own reminder, got {reminder_count}"
            );
        });
    });
}

/// m8: search-only loop past exhaustion, with the model's final response a
/// plain text answer. The stopping search response (followups > MAX) must not
/// push another pause reminder, so the conversation holds exactly one.
#[test]
fn search_only_loop_ending_on_text_answer_keeps_a_single_pause_reminder() {
    const PAUSE_REMINDER: &str = "Tool search is paused after 4 searches without using a tool; use the tools already loaded or answer.";

    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for index in 0..6 {
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item(&format!("call_M8_{index}"))]),
                );
            }
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[serde_json::json!({
                    "type": "message",
                    "id": "msg_M8",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "Done.", "annotations": []}]
                })]),
            );

            let fixture = native_answer_actor(&server).await;
            seed_codex_family(&fixture.actor).await;
            seed_searchable_mcp(&fixture.actor);

            let outcome = run_discovery_turn(&server, &fixture.actor, "req-m8-text-end").await;
            pump_local_tasks().await;
            assert!(
                matches!(
                    outcome,
                    Ok(TurnOutcome::Completed {
                        stop: CompletedStop::EndTurn,
                        ..
                    })
                ),
                "m8 turn must complete: {:?}",
                outcome.as_ref().err()
            );
            assert_eq!(server.request_count_for("/v1/responses"), 6);

            let conversation = fixture.actor.chat_state_handle.get_conversation().await;
            let reminder_count = conversation
                .iter()
                .filter(|item| {
                    matches!(item, ConversationItem::User(_))
                        && item.text_content().contains(PAUSE_REMINDER)
                })
                .count();
            assert_eq!(
                reminder_count, 1,
                "the stopping search response must not add a second pause reminder, got {reminder_count}"
            );
        });
    });
}

/// A late interjection that continues the turn must not leave a stop notice
/// behind: it is emitted 0 times when the continuation ends with a plain text
/// answer. Kills the mutants that move the notice before the pre-bookkeeping
/// interjection drain (m5a, m5c, m5d). It does NOT kill m5b (notice between
/// that drain and bookkeeping): the resources-lock stall used here does not
/// reliably hold the turn after that drain, so the interjection is absorbed by
/// the earlier drain. m5b remains an open gap.
#[test]
fn stop_notice_waits_for_late_interjection_admitted_during_bookkeeping() {
    const STOP_NOTICE: &str =
        "The turn stopped because the model kept searching for tools without using one.";

    on_session_stack(|| {
        run_paused(|| async {
            use xai_grok_test_support::{InferenceEndpoint, InferenceRequestMatcher};

            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for index in 0..5 {
                server.enqueue_response(
                    "/v1/responses",
                    discovery_only_response(&[lone_client_call_item(&format!("call_LB_{index}"))]),
                );
            }
            let mut blocked = server.expect_response_blocked(
                "lb-exhaust",
                InferenceRequestMatcher::foreground_containing(
                    InferenceEndpoint::Responses,
                    "call_LB_4",
                ),
                discovery_only_response(&[lone_client_call_item("call_LB_5")]),
            );
            server.enqueue_response(
                "/v1/responses",
                discovery_only_response(&[serde_json::json!({
                    "type": "message",
                    "id": "msg_LB",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "Final answer.", "annotations": []}]
                })]),
            );

            let mut fixture = native_answer_actor(&server).await;
            seed_codex_family(&fixture.actor).await;
            seed_searchable_mcp(&fixture.actor);

            let actor_for_turn = fixture.actor.clone();
            let turn_handle = tokio::task::spawn_local(async move {
                tokio::time::timeout(
                    Duration::from_secs(300),
                    actor_for_turn.process_conversation_turn_with_recovery(
                        "req-lb-late-interjection",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    ),
                )
                .await
                .expect("late-interjection turn must finish within timeout")
            });

            tokio::time::timeout(Duration::from_secs(300), blocked.wait_blocked())
                .await
                .expect("sixth request must arrive before timeout");
            // Hold the tool-bridge resources lock: turn-end bookkeeping awaits it
            // (emit_turn_end_plan_cleanup), after the pre-bookkeeping interjection drain.
            let resources = fixture.actor.tool_bridge_handle().shared_resources().await;
            let resources_guard = resources.lock().await;
            blocked.release();

            // Wait until the released sixth response has been delivered, then give
            // the turn time to reach the bookkeeping await on the resources lock.
            assert!(server.request_count_for("/v1/responses") >= 6);
            for _ in 0..2000 {
                tokio::task::yield_now().await;
            }
            fixture
                .actor
                .pending_interjections
                .push(PendingInterjection {
                    text: "Late note admitted during bookkeeping.".to_string(),
                    attachments: vec![],
                });
            drop(resources_guard);

            let outcome = turn_handle
                .await
                .expect("late-interjection turn task panicked");
            pump_local_tasks().await;
            assert!(
                matches!(
                    outcome,
                    Ok(TurnOutcome::Completed {
                        stop: CompletedStop::EndTurn,
                        ..
                    })
                ),
                "late-interjection turn must end cleanly: {:?}",
                outcome.as_ref().err()
            );
            assert_eq!(server.request_count_for("/v1/responses"), 7);
            let inputs = request_inputs(&server);
            assert!(
                inputs[6].iter().any(|item| item
                    .to_string()
                    .contains("Late note admitted during bookkeeping.")),
                "seventh request must carry the late interjection"
            );

            let mut chunks = Vec::new();
            while let Ok(event) = fixture.event_rx.try_recv() {
                if let SessionEvent::Notification(SessionNotification::Acp(notification)) = event
                    && let acp::SessionUpdate::AgentMessageChunk(chunk) = notification.update
                {
                    chunks.push(serde_json::to_value(chunk).unwrap());
                }
            }
            let notice_count = chunks
                .iter()
                .filter(|chunk| chunk.to_string().contains(STOP_NOTICE))
                .count();
            assert_eq!(
                notice_count, 0,
                "stop notice must not be emitted when a late interjection continues the turn, got {notice_count}"
            );
        });
    });
}

/// Interactions runs search as an ordinary function with a portable result.
/// The genuine thought signature and accepted pair survive re-entry.
#[test]
fn interactions_turn_loop_replays_client_search_as_an_ordinary_function() {
    on_session_stack(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let local = tokio::task::LocalSet::new();
        rt.block_on(local.run_until(async {
            let captured: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured_srv = captured.clone();

            let turn1_sse = concat!(
                "event: step.start\n",
                "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\",\"signature\":\"SIG_INTER_T1\"}}\n\n",
                "event: step.stop\n",
                "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                "event: step.start\n",
                "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"function_call\",\"id\":\"call_inter_ts_1\",\"name\":\"search_tool\",\"arguments\":{}}}\n\n",
                "event: step.delta\n",
                "data: {\"event_type\":\"step.delta\",\"index\":1,\"delta\":{\"type\":\"arguments_delta\",\"arguments\":\"{\\\"query\\\":\\\"shipping ETA\\\",\\\"limit\\\":4}\"}}\n\n",
                "event: step.stop\n",
                "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
                "event: interaction.completed\n",
                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"\",\"status\":\"requires_action\"}}\n\n",
                "event: done\n",
                "data: [DONE]\n\n",
            );
            let turn2_sse = concat!(
                "event: step.start\n",
                "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\",\"content\":[{\"type\":\"text\",\"text\":\"Loaded lookup_eta.\"}]}}\n\n",
                "event: step.stop\n",
                "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                "event: interaction.completed\n",
                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"\",\"status\":\"completed\"}}\n\n",
                "event: done\n",
                "data: [DONE]\n\n",
            );

            let app = axum::Router::new().route(
                "/v1beta/interactions",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let captured_srv = captured_srv.clone();
                    async move {
                        let req_idx = {
                            let mut guard = captured_srv.lock().unwrap();
                            guard.push(body);
                            guard.len()
                        };
                        let sse = if req_idx == 1 { turn1_sse } else { turn2_sse };
                        axum::response::Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(axum::body::Body::from(sse))
                            .unwrap()
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_task = tokio::task::spawn_local(async move {
                let _ = axum::serve(listener, app).await;
            });
            let base_url = format!("http://{addr}/v1beta");

            let sampling_cfg = xai_grok_sampler::SamplerConfig {
                base_url: base_url.clone(),
                api_key: Some("test-key".to_string()),
                model: "gemini-helium".to_string(),
                api_backend: xai_grok_sampler::ApiBackend::Interactions,
                auth_scheme: xai_grok_sampling_types::AuthScheme::XGoogApiKey,
                context_window: 256_000,
                max_retries: Some(0),
                idle_timeout_secs: Some(30),
                ..Default::default()
            };
            let (sampler_event_tx, mut sampler_event_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_grok_sampler::SamplingEvent>();
            let sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                sampling_cfg,
                sampler_no_retries(),
                sampler_event_tx,
            );
            let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            super::support::drain_gateway(gateway_rx);
            let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            super::support::drain_persistence(persistence_rx);

            let mut actor = super::support::create_test_actor(
                0,
                256_000,
                85,
                gateway_tx,
                persistence_tx,
            )
            .await;
            actor.sampler_handle = sampler_handle;
            actor.max_retries = 0;
            actor.supports_backend_search.set(true);
            install_ordinary_tool(&actor).await;

            let mut entry = crate::agent::config::ModelEntry::fallback(
                "gemini-helium",
                &crate::agent::config::EndpointsConfig::default(),
            );
            entry.info.model_family = Some("google".into());
            entry.info.api_backend = crate::sampling::ApiBackend::Interactions;
            entry.info.auth_scheme = xai_grok_sampling_types::AuthScheme::XGoogApiKey;
            entry.info.supports_search_tool = true;
            entry.info.tool_search = xai_grok_sampling_types::ToolSearchMode::Client;
            entry.api_base_url = Some(base_url.clone());
            entry.api_key = Some("test-key".to_string());
            actor
                .models_manager
                .insert_test_entry("gemini-helium", entry);
            actor
                .models_manager
                .set_current_model_id(acp::ModelId::new("gemini-helium"));

            // The turn is rebuilt from the captured transport. Bind its test
            // credential so thought replay has a stable account scope.
            let mut binding = actor
                .chat_state_handle
                .capture_transport_binding()
                .await
                .expect("sampling transport");
            binding.credentials.api_key = Some("test-key".into());
            binding.credentials.auth_type = xai_chat_state::AuthType::ApiKey;
            binding.credentials.route = None;
            let cfg = &mut binding.config;
            cfg.base_url = base_url;
            cfg.api_backend = xai_grok_sampling_types::ApiBackend::Interactions;
            cfg.model = "gemini-helium".to_string();
            cfg.supports_search_tool = true;
            cfg.tool_search = xai_grok_sampling_types::ToolSearchMode::Client;
            actor.chat_state_handle.install_transport_binding(binding).await.unwrap();
            seed_searchable_mcp(&actor);
            actor
                .chat_state_handle
                .push_user_message(ConversationItem::user("find shipping ETA tool"));

            let actor = Arc::new(actor);
            let drainer = actor.clone();
            tokio::task::spawn_local(async move {
                while let Some(event) = sampler_event_rx.recv().await {
                    drainer.handle_sampling_event(event).await;
                }
            });

            let outcome = tokio::time::timeout(
                Duration::from_secs(30),
                actor.process_conversation_turn_with_recovery(
                    "req-pr-b-inter",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                    &mut Default::default(),
                ),
            )
            .await
            .expect("turn must finish within timeout");
            pump_local_tasks().await;
            server_task.abort();

            assert!(
                outcome.is_ok(),
                "Interactions client tool_search turn must succeed: {:?}",
                outcome.as_ref().err()
            );

            let bodies = captured.lock().unwrap().clone();
            assert_eq!(bodies.len(), 2, "must execute Turn 1 + Turn 2 re-entry");

            assert_eq!(bodies[0]["store"], serde_json::json!(false));
            for (index, body) in bodies.iter().enumerate() {
                let tools = body["tools"].as_array().expect("tools array");
                assert!(tools.iter().any(|tool|
                    tool["type"] == "function" && tool["name"] == "search_tool"));
                assert!(!tools.iter().any(|tool| tool["type"] == "tool_search"));
                assert_eq!(tools.iter().any(|tool| tool["name"] == "shipping__lookup_eta"), index == 1);
            }

            let input1 = bodies[1]["input"].as_array().expect("input steps array");
            let thought_step = input1
                .iter()
                .find(|s| s["type"] == "thought")
                .expect("Turn 2 must replay Step::Thought");
            assert_eq!(
                thought_step["signature"],
                serde_json::json!("SIG_INTER_T1"),
                "B1: Turn 2 must preserve genuine Turn-1 thought signature, not skip sentinel: {input1:?}"
            );
            let fr = input1
                .iter()
                .find(|s| s["type"] == "function_result" && s["call_id"] == "call_inter_ts_1")
                .expect("Turn 2 must replay function_result for call_inter_ts_1");
            assert!(fr["result"].to_string().contains("shipping__lookup_eta"));
            assert!(!fr["result"].to_string().contains("properties"));
            let disc = transcript_discovery_items(&actor).await;
            assert_eq!(disc.len(), 2);
            assert_search_pair(&disc, "call_inter_ts_1", vec![shipping_tool_definition()]);

        }));
    });
}

#[test]
fn interrupted_hosted_search_is_inert_only_in_a_later_messages_turn() {
    use super::turn::project_interrupted_search;
    use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;

    let call = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(serde_json::json!({
            "type": "server_tool_use", "name": "tool_search_tool_regex",
            "id": "srvtoolu_old", "input": {"query":"abc"}
        }))
        .unwrap(),
    };
    let answer = ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(serde_json::json!({
            "type": "tool_search_tool_result", "tool_use_id":"srvtoolu_old",
            "content":{"type":"tool_search_tool_search_result", "tool_references":[]}
        }))
        .unwrap(),
    };
    let user = ConversationItem::user("new prompt");
    let history = [call.clone(), user.clone()];
    let mut sent = history.clone();
    project_interrupted_search(&mut sent, 1);
    assert!(matches!(sent[0], ConversationItem::Assistant(_)));
    assert!(history[0].discovery().is_some());
    assert_eq!(sent[1].text_content(), user.text_content());

    for (mut items, prior) in [
        (history.to_vec(), 0),
        (
            vec![call.clone(), ConversationItem::tool_result("client", "ok")],
            2,
        ),
        (vec![call.clone(), call.clone(), user.clone()], 2),
        (vec![answer.clone(), user.clone()], 1),
        (vec![call, answer, user], 2),
    ] {
        let original = serde_json::to_vec(&items).unwrap();
        project_interrupted_search(&mut items, prior);
        assert_eq!(serde_json::to_vec(&items).unwrap(), original);
    }
}

#[test]
fn responses_server_guard_lowers_only_interrupted_searches_before_a_new_prompt() {
    use super::turn::project_interrupted_search;
    use xai_grok_sampling_types::conversation::{
        ConversationRequest, ToolCall,
        local_tool_search_guard::{LocalBlock, local_tool_search_guard_with_live_pending},
        tool_search::ToolSearchItem,
    };

    let mut server = lone_client_call_item("server");
    server["execution"] = serde_json::json!("server");
    let hosted = serde_json::json!({
        "type": "server_tool_use", "name": "tool_search_tool_regex",
        "id": "srvtoolu_pending", "input": {"query":"abc"}
    });
    let guard = |request: &ConversationRequest, pending: &[String]| {
        local_tool_search_guard_with_live_pending(&request.deferred_guard_view(), false, pending)
    };
    for raw in [hosted.clone(), lone_client_call_item("client"), server] {
        let call = ConversationItem::Discovery {
            item: ToolSearchItem::from_wire(raw).unwrap(),
        };
        let mut request = ConversationRequest::from_items(vec![
            ConversationItem::user("find a tool"),
            call.clone(),
        ]);
        request.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
        project_interrupted_search(&mut request.items, 2);
        assert_eq!(guard(&request, &[]), Err(LocalBlock::UnansweredCall));
        request.items.push(ConversationItem::user_meta("continue"));
        project_interrupted_search(&mut request.items, 2);
        assert_eq!(guard(&request, &[]), Err(LocalBlock::UnansweredCall));

        request.items.push(ConversationItem::user("new prompt"));
        let mut send = request.clone();
        project_interrupted_search(&mut send.items, 2);
        assert_eq!(guard(&send, &[]), Ok(()));
        assert!(request.items[1].discovery().is_some());
        assert!(send.items[1].discovery().is_none());
        assert!(send.visible_deferred_tools().is_empty());

        send.items.push(call);
        project_interrupted_search(&mut send.items, 2);
        assert_eq!(guard(&send, &[]), Err(LocalBlock::UnansweredCall));
    }

    let mut pending = ConversationRequest::from_items(vec![
        ConversationItem::user("still running"),
        ConversationItem::Discovery {
            item: ToolSearchItem::from_wire(hosted).unwrap(),
        },
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            id: "read".into(),
            name: "read_file".into(),
            namespace: None,
            arguments: "{}".into(),
        }]),
        ConversationItem::tool_result("read", "ok"),
    ]);
    pending.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
    project_interrupted_search(&mut pending.items, 4);
    assert_eq!(guard(&pending, &[]), Err(LocalBlock::UnansweredCall));
    assert_eq!(guard(&pending, &["srvtoolu_pending".into()]), Ok(()));
}
