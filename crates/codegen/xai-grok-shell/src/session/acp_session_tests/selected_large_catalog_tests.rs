// Selected Messages turns over a large deferred tool catalog.
//
// The first response carries a native server search and an ordinary client call; the client
// result then goes back through a Selected compound projection. That projection commit retains
// one eligible schema per catalog tool, so if storage repeats its durability barriers for every
// retained dependency on every commit, the commit cost grows with the catalog and can pass the
// chat-state acknowledgement deadline. These tests pin both the outcome and the I/O shape.

/// Phases the storage probe sees for one Selected projection commit, from its first ordinary
/// history barrier to its acknowledgement.
#[derive(Debug, Default, Clone)]
struct CatalogProjectionCommit {
    dependency_syncs: usize,
    dependency_reuses: usize,
    elapsed: std::time::Duration,
}

#[derive(Debug)]
struct CatalogTurn {
    code: String,
    message: String,
    completed: bool,
    primary_requests: usize,
    client_executions: usize,
    continuation_has_client_result: bool,
    commits: Vec<CatalogProjectionCommit>,
}

impl CatalogTurn {
    fn last_commit(&self) -> &CatalogProjectionCommit {
        self.commits
            .last()
            .unwrap_or_else(|| panic!("no acknowledged Selected projection commit: {self:?}"))
    }
}

fn catalog_projection_commits(
    events: &[(&'static str, std::time::Instant)],
) -> Vec<CatalogProjectionCommit> {
    let mut commits = Vec::new();
    let mut open: Option<(std::time::Instant, CatalogProjectionCommit)> = None;
    for (phase, at) in events {
        match *phase {
            "before_history_file_sync" => open = Some((*at, CatalogProjectionCommit::default())),
            "dependency_file_sync" => {
                if let Some((_, commit)) = open.as_mut() {
                    commit.dependency_syncs += 1;
                }
            }
            "dependency_durable_reuse" => {
                if let Some((_, commit)) = open.as_mut() {
                    commit.dependency_reuses += 1;
                }
            }
            "acknowledgement" => {
                if let Some((started, mut commit)) = open.take() {
                    commit.elapsed = at.duration_since(started);
                    commits.push(commit);
                }
            }
            _ => {}
        }
    }
    commits
}

const CATALOG_CALL_ID: &str = "toolu_catalog_client_call";

fn catalog_first_response() -> Vec<Value> {
    vec![
        json!({"type":"message_start","message":{
            "id":"msg_catalog_first","type":"message","role":"assistant","model":"test",
            "content":[],"stop_reason":null,"usage":{"input_tokens":9,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"server_tool_use","id":"srvtoolu_catalog_search",
            "name":"tool_search_tool_bm25","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{
            "type":"input_json_delta","partial_json":"{\"query\":\"catalog lookup\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"tool_search_tool_result","tool_use_id":"srvtoolu_catalog_search",
            "content":{"type":"tool_search_tool_search_result","tool_references":[
                {"type":"tool_reference","tool_name":"catalog__lookup"}]}}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{
            "type":"tool_use","id":CATALOG_CALL_ID,"name":"catalog__lookup","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{
            "type":"input_json_delta","partial_json":"{\"target\":\"row\"}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
            "usage":{"input_tokens":9,"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]
}

/// One Selected Messages prompt whose first response searches, then calls one of `tool_count`
/// registered MCP tools; the scripted second response ends the turn.
fn selected_catalog_turn(tool_count: usize) -> CatalogTurn {
    assert!(tool_count >= 1);
    let (sender, receiver) = std::sync::mpsc::channel();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response("/v1/messages", native_history_script(catalog_first_response()));
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("catalog turn finished"),
                );
                let events = Arc::new(std::sync::Mutex::new(Vec::new()));
                let recorded = events.clone();
                crate::session::persistence::set_next_native_projection_probe(Arc::new(move |phase| {
                    recorded.lock().unwrap().push((phase, std::time::Instant::now()));
                    Ok(())
                }));
                let session = NativeHistorySession::new(&server).await;
                let actor = session.actor.clone();
                let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
                sampling.supports_search_tool = true;
                actor.chat_state_handle.update_sampling_config(sampling);
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                actor.models_manager.insert_test_entry("test", entry);
                actor.attach_non_interactive.set(true);
                actor.mcp_state.lock().await.finish_init();
                actor.mcp_state.lock().await.complete_init();
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                actor
                    .agent
                    .borrow()
                    .tool_bridge()
                    .register_mcp_tools(
                        "catalog__lookup".into(),
                        U5aClientTool {
                            name: "catalog__lookup",
                            kind: xai_grok_tools::types::tool::ToolKind::Other,
                            executions: executions.clone(),
                        },
                        Some(schema.clone()),
                    )
                    .unwrap();
                for index in 1..tool_count {
                    let name: &'static str =
                        Box::leak(format!("catalog__filler_{index:03}").into_boxed_str());
                    actor
                        .agent
                        .borrow()
                        .tool_bridge()
                        .register_mcp_tools(
                            name.into(),
                            U5aClientTool {
                                name,
                                kind: xai_grok_tools::types::tool::ToolKind::Other,
                                executions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                            },
                            Some(schema.clone()),
                        )
                        .unwrap();
                }
                actor
                    .workspace_ops
                    .bind_local_session(
                        &actor.session_id_string(),
                        actor.tool_context.cwd.as_path().to_path_buf(),
                        actor.tool_context.hunk_tracker_handle.clone(),
                        actor.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                assert_eq!(
                    super::switch_projection::select_native_history(
                        xai_grok_sampling_types::ApiBackend::Messages,
                        true,
                        true
                    ),
                    xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
                    "the opted-in Messages row with search must select native history"
                );
                let outcome =
                    run_native_history_prompt(&actor, "look the row up in the catalog", "selected-catalog")
                        .await;
                let field = |key: &str| {
                    outcome
                        .as_ref()
                        .err()
                        .and_then(|error| error.data.as_ref())
                        .and_then(|data| data.get(key))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                };
                let sent: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|request| request.path == "/v1/messages")
                    .collect();
                let continuation_has_client_result = sent.get(1).is_some_and(|request| {
                    request.body.as_ref().and_then(|body| body["messages"].as_array()).is_some_and(
                        |messages| {
                            messages
                                .iter()
                                .flat_map(|message| message["content"].as_array().into_iter().flatten())
                                .any(|block| {
                                    block["type"] == "tool_result" && block["tool_use_id"] == CATALOG_CALL_ID
                                })
                        },
                    )
                });
                let commits = catalog_projection_commits(&events.lock().unwrap());
                sender
                    .send(CatalogTurn {
                        code: field("code"),
                        message: field("message"),
                        completed: outcome.is_ok(),
                        primary_requests: sent.len(),
                        client_executions: executions.load(std::sync::atomic::Ordering::SeqCst),
                        continuation_has_client_result,
                        commits,
                    })
                    .unwrap();
            });
        });
    });
    let turn = receiver.recv().unwrap();
    eprintln!(
        "SELECTED_CATALOG tools={tool_count} completed={} code={} primary_requests={} executions={} commits={:?}",
        turn.completed, turn.code, turn.primary_requests, turn.client_executions, turn.commits
    );
    turn
}

fn assert_selected_catalog_turn_completes(tool_count: usize) -> CatalogTurn {
    let turn = selected_catalog_turn(tool_count);
    assert_eq!(turn.client_executions, 1, "the client call runs exactly once: {turn:?}");
    assert!(
        turn.completed,
        "a Selected search + client turn over {tool_count} tools must complete: code={} message={}",
        turn.code, turn.message
    );
    assert_eq!(turn.primary_requests, 2, "the continuation must reach its primary request: {turn:?}");
    assert!(turn.continuation_has_client_result, "the continuation carries the client result: {turn:?}");
    turn
}

#[test]
fn selected_catalog_search_then_client_call_completes_with_one_tool() {
    assert_selected_catalog_turn_completes(1);
}

/// Stated bound: the catalog may add no per-tool barrier to a projection commit. Every eligible
/// schema was made durable by the earlier capture in the same process, so the continuation commit
/// syncs only its new dependencies and reuses the rest.
const CATALOG_COMMIT_SYNC_SLACK: usize = 2;
/// Barriers one continuation projection commit may take regardless of catalog size (11 observed:
/// the new checkpoint parts, metadata, image, commit record, backup and staging).
const CATALOG_COMMIT_SYNC_CEILING: usize = 24;

/// The deadline failure depends on how slow stable storage is, so the barrier count is asserted
/// as well: on a fast disk the old per-commit re-sync of all 300 schemas fits in the deadline,
/// but it is still 300 barriers that a slower or busier disk turns into a refusal.
#[test]
fn selected_catalog_search_then_client_call_completes_with_300_tools() {
    let turn = assert_selected_catalog_turn_completes(300);
    let commit = turn.last_commit();
    assert!(
        commit.dependency_syncs <= CATALOG_COMMIT_SYNC_CEILING,
        "the continuation projection commit re-synced the catalog: {commit:?}"
    );
}

#[test]
fn selected_projection_commit_dependency_io_is_flat_in_catalog_size() {
    let small = assert_selected_catalog_turn_completes(1);
    let large = assert_selected_catalog_turn_completes(300);
    let (small, large) = (small.last_commit().clone(), large.last_commit().clone());
    assert!(
        large.dependency_syncs <= small.dependency_syncs + CATALOG_COMMIT_SYNC_SLACK,
        "projection commit barriers grew with the catalog: 1 tool {small:?}, 300 tools {large:?}"
    );
    assert!(
        large.dependency_reuses >= 299,
        "every unchanged catalog schema is reused, not re-synced: {large:?}"
    );
    eprintln!(
        "SELECTED_CATALOG_SCALING ack_ms_1={} ack_ms_300={} syncs_1={} syncs_300={} reuses_300={}",
        small.elapsed.as_millis(),
        large.elapsed.as_millis(),
        small.dependency_syncs,
        large.dependency_syncs,
        large.dependency_reuses
    );
}

/// Probe for the I/O table: tool counts from the `SELECTED_CATALOG_PROBE_TOOLS` list
/// (comma separated); does nothing when it is unset.
#[test]
fn selected_catalog_io_probe() {
    let Ok(counts) = std::env::var("SELECTED_CATALOG_PROBE_TOOLS") else {
        return;
    };
    for count in counts.split(',').map(|count| count.trim().parse::<usize>().unwrap()) {
        let turn = selected_catalog_turn(count);
        eprintln!(
            "SELECTED_CATALOG_PROBE tools={count} completed={} code={} primary_requests={} commits={}",
            turn.completed,
            turn.code,
            turn.primary_requests,
            turn.commits
                .iter()
                .map(|commit| format!(
                    "[syncs={} reuses={} ms={}]",
                    commit.dependency_syncs,
                    commit.dependency_reuses,
                    commit.elapsed.as_millis()
                ))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
}
