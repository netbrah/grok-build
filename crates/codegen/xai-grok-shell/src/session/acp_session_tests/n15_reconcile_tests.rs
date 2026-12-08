// Reconciling a refused Selected projection on the next owner registration (n15).
//
// A Selected continuation refused `Indeterminate` keeps its staged projection pending in memory,
// and the next owner registration re-sends it before reading the native history back
// (xai-chat-state actor/mod.rs:1257, :1324-1365). These tests drive the two shortest paths where
// that re-send goes wrong and assert the safe outcome, so each is RED until reconcile changes:
//
// - landed late: the refused write lands after the refusal and the next prompt is appended to
//   the chat file. The re-send is acknowledged through the idempotent path, and the adopt at
//   actor/mod.rs:1353 replaces memory with the staged after image, dropping the next prompt.
// - never landed: the write never lands and the next prompt grows the chat file. The re-send
//   fails StaleHistory, pending stays set, and every later Selected registration is refused
//   `native_history_owner_refused` (turn.rs:3273) until the process restarts.
//
// They are ignored so the shell gate is not blocked while the reconcile design is open.

const N15_CALL_ID: &str = "toolu_n15_client_call";

fn n15_first_response() -> Vec<Value> {
    vec![
        json!({"type":"message_start","message":{
            "id":"msg_n15_first","type":"message","role":"assistant","model":"test",
            "content":[],"stop_reason":null,"usage":{"input_tokens":9,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"server_tool_use","id":"srvtoolu_n15_search",
            "name":"tool_search_tool_bm25","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{
            "type":"input_json_delta","partial_json":"{\"query\":\"catalog lookup\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"tool_search_tool_result","tool_use_id":"srvtoolu_n15_search",
            "content":{"type":"tool_search_tool_search_result","tool_references":[
                {"type":"tool_reference","tool_name":"n15__lookup"}]}}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{
            "type":"tool_use","id":N15_CALL_ID,"name":"n15__lookup","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{
            "type":"input_json_delta","partial_json":"{\"target\":\"row\"}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
            "usage":{"input_tokens":9,"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]
}

type N15Probe = Arc<dyn Fn(&'static str) -> std::io::Result<()> + Send + Sync>;

/// A Selected Messages session with `tool_count` registered MCP tools, all qualified, one of them
/// (`n15__lookup`) counting its executions. `probe` sees every storage phase.
async fn n15_session(
    server: &MockInferenceServer,
    tool_count: usize,
    probe: N15Probe,
) -> (NativeHistorySession, Arc<std::sync::atomic::AtomicUsize>) {
    assert!(tool_count >= 1);
    crate::session::persistence::set_next_native_projection_probe(probe);
    let session = NativeHistorySession::new(server).await;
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
            "n15__lookup".into(),
            U5aClientTool {
                name: "n15__lookup",
                kind: xai_grok_tools::types::tool::ToolKind::Other,
                executions: executions.clone(),
            },
            Some(schema.clone()),
        )
        .unwrap();
    for index in 1..tool_count {
        let name: &'static str = Box::leak(format!("n15__filler_{index:03}").into_boxed_str());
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
    (session, executions)
}

fn n15_error_field(outcome: &Result<super::types::TurnOutcome, acp::Error>, key: &str) -> String {
    outcome
        .as_ref()
        .err()
        .and_then(|error| error.data.as_ref())
        .and_then(|data| data.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

const N15_NEXT_PROMPT: &str = "second prompt after the refusal";

/// A Selected session after its continuation projection was refused `Indeterminate` and the
/// next prompt ran.
#[derive(Debug)]
struct N15Reconcile {
    refused_code: String,
    refused_message: String,
    client_executions: usize,
    next_code: String,
    next_message: String,
    third_code: Option<String>,
    third_message: Option<String>,
    /// (commit counter at the acknowledgement, its after image has the refused turn's client
    /// result, its after image has the next prompt)
    published: Vec<(usize, bool, bool)>,
    published_before_next: usize,
    memory_has_next_prompt: bool,
    chat_file_has_next_prompt: bool,
}

/// Refuse a Selected continuation with a projection write that holds the storage lock past both
/// acknowledgement waits and then fails. The actor's second attempt is queued behind it in the
/// serial persistence worker and lands once the first fails, after the refusal: the write lands
/// late. With `never_land`, every projection write fails until the next prompt starts, so the
/// pending projection never lands while the next prompt grows the chat file. With `third_turn`,
/// one more prompt runs afterwards.
fn n15_refused_then_next(never_land: bool, third_turn: bool) -> N15Reconcile {
    let (sender, receiver) = std::sync::mpsc::channel();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server
                    .enqueue_response("/v1/messages", native_history_script(n15_first_response()));
                for reply in ["next turn finished", "third turn finished", "spare reply"] {
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse(reply),
                    );
                }
                let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let session_dir: Arc<std::sync::OnceLock<std::path::PathBuf>> = Default::default();
                let published = Arc::new(std::sync::Mutex::new(Vec::<(usize, bool, bool)>::new()));
                let executed: Arc<std::sync::OnceLock<Arc<std::sync::atomic::AtomicUsize>>> =
                    Default::default();
                let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let (counter, dir, log, ran, hold, release) = (
                    commits.clone(),
                    session_dir.clone(),
                    published.clone(),
                    executed.clone(),
                    held.clone(),
                    released.clone(),
                );
                let probe: N15Probe = Arc::new(move |phase| {
                    match phase {
                        "before_history_file_sync" => {
                            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let after_client = ran.get().is_some_and(|ran| {
                                ran.load(std::sync::atomic::Ordering::SeqCst) > 0
                            });
                            if after_client && !hold.swap(true, std::sync::atomic::Ordering::SeqCst)
                            {
                                std::thread::sleep(std::time::Duration::from_secs(11));
                                return Err(std::io::Error::other(
                                    "held projection write fails late",
                                ));
                            }
                            if never_land
                                && after_client
                                && !release.load(std::sync::atomic::Ordering::SeqCst)
                            {
                                return Err(std::io::Error::other("projection write fails"));
                            }
                        }
                        "acknowledgement" => {
                            let native = dir.get().map(|root| n15_native_history_dir(root));
                            let authority: Value = native
                                .as_ref()
                                .and_then(|dir| std::fs::read(dir.join("authority.json")).ok())
                                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                                .unwrap_or(Value::Null);
                            let image = authority["after_image"]["blob"]["digest"]
                                .as_str()
                                .and_then(|digest| {
                                    std::fs::read_to_string(
                                        native
                                            .as_ref()?
                                            .join("history")
                                            .join(format!("{digest}.jsonl")),
                                    )
                                    .ok()
                                })
                                .unwrap_or_default();
                            log.lock().unwrap().push((
                                counter.load(std::sync::atomic::Ordering::SeqCst),
                                image.contains(N15_CALL_ID),
                                image.contains(N15_NEXT_PROMPT),
                            ));
                        }
                        _ => {}
                    }
                    Ok(())
                });
                let (session, executions) = n15_session(&server, 2, probe).await;
                executed.set(executions.clone()).unwrap();
                session_dir
                    .set(session.directory.path().to_path_buf())
                    .unwrap();
                let refused = run_native_history_prompt(
                    &session.actor,
                    "look the row up in the catalog",
                    "selected-pending-refused",
                )
                .await;
                // Let the held write finish failing.
                tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                let published_before_next = published.lock().unwrap().len();
                released.store(true, std::sync::atomic::Ordering::SeqCst);
                let next = run_native_history_prompt(
                    &session.actor,
                    N15_NEXT_PROMPT,
                    "selected-pending-next",
                )
                .await;
                let third = if third_turn {
                    Some(
                        run_native_history_prompt(
                            &session.actor,
                            "third prompt after the refusal",
                            "selected-pending-third",
                        )
                        .await,
                    )
                } else {
                    None
                };
                let memory = serde_json::to_string(
                    &session.actor.chat_state_handle.get_conversation().await,
                )
                .unwrap();
                let (respond_to, flushed) = tokio::sync::oneshot::channel();
                session
                    .persistence
                    .tx
                    .send(PersistenceMsg::FlushAndAck { respond_to })
                    .unwrap();
                let _ = tokio::time::timeout(NATIVE_TIMEOUT, flushed).await;
                use crate::session::storage::StorageAdapter as _;
                let disk = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                    session.directory.path().to_path_buf(),
                )
                .load_session(&session.actor.session_info)
                .await
                .map(|loaded| serde_json::to_string(&loaded.chat_history).unwrap())
                .unwrap_or_default();
                sender
                    .send(N15Reconcile {
                        refused_code: n15_error_field(&refused, "code"),
                        refused_message: n15_error_field(&refused, "message"),
                        client_executions: executions.load(std::sync::atomic::Ordering::SeqCst),
                        next_code: n15_error_field(&next, "code"),
                        next_message: n15_error_field(&next, "message"),
                        third_code: third.as_ref().map(|third| n15_error_field(third, "code")),
                        third_message: third
                            .as_ref()
                            .map(|third| n15_error_field(third, "message")),
                        published: published.lock().unwrap().clone(),
                        published_before_next,
                        memory_has_next_prompt: memory.contains(N15_NEXT_PROMPT),
                        chat_file_has_next_prompt: disk.contains(N15_NEXT_PROMPT),
                    })
                    .unwrap();
                drop(session);
            });
        });
    });
    let observed = receiver.recv().unwrap();
    eprintln!("N15_RECONCILE never_land={never_land} {observed:?}");
    observed
}

/// Documents current behavior; it is not a ruling on intent. A Selected continuation whose
/// projection write outlives both acknowledgement waits is refused `Indeterminate`, yet the
/// refused turn's projection (its client result included) still commits: the actor's second
/// attempt stays queued in the persistence actor and lands once the held first attempt fails,

fn n15_native_history_dir(root: &std::path::Path) -> std::path::PathBuf {
    fn find(directory: &std::path::Path) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(directory).ok()? {
            let path = entry.ok()?.path();
            if path.is_dir() {
                if path
                    .file_name()
                    .is_some_and(|name| name == "native_history")
                {
                    return Some(path);
                }
                if let Some(found) = find(&path) {
                    return Some(found);
                }
            }
        }
        None
    }
    find(root).unwrap_or_else(|| root.join("native_history"))
}

/// Landed late: after reconcile, memory still holds the next prompt the chat file holds.
#[test]
#[ignore = "n15: pending formal"]
fn n15_landed_late_reconcile_keeps_the_next_prompt_in_memory() {
    let observed = n15_refused_then_next(false, false);
    assert!(
        observed.published[..observed.published_before_next]
            .iter()
            .any(|published| published.1),
        "setup: the refused projection landed before the next prompt: {observed:?}"
    );
    assert!(
        observed.chat_file_has_next_prompt,
        "setup: the next prompt reached the chat file: {observed:?}"
    );
    assert!(
        observed.memory_has_next_prompt,
        "reconcile dropped the next prompt from memory: {observed:?}"
    );
}

/// Never landed: once the next prompt grew the chat file, later Selected registrations are not
/// refused by the stale pending projection.
#[test]
#[ignore = "n15: pending formal"]
fn n15_never_landed_grown_chat_file_does_not_wedge_selected_registration() {
    let observed = n15_refused_then_next(true, true);
    assert!(
        !observed.published[..observed.published_before_next]
            .iter()
            .any(|published| published.1),
        "setup: the refused projection never landed: {observed:?}"
    );
    assert!(
        observed.chat_file_has_next_prompt,
        "setup: the next prompt reached the chat file: {observed:?}"
    );
    assert_ne!(
        observed.next_code, "native_history_owner_refused",
        "the next registration was refused: {observed:?}"
    );
    assert_ne!(
        observed.third_code.as_deref(),
        Some("native_history_owner_refused"),
        "a later registration was still refused: {observed:?}"
    );
}
