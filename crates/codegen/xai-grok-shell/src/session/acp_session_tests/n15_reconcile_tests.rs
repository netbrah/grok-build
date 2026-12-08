// Reconciling a refused Selected projection's pending record (n15).
//
// A Selected continuation refused `Indeterminate` keeps its staged projection pending in memory,
// and the next owner registration reconciles it before reading native history back
// (xai-chat-state actor/mod.rs `reconcile_native_projection`). The write can land after the
// refusal, and later items reach memory and the chat file before the reconcile runs.
//
// - The two `n15_trace_*` tests drive the shortest failing paths end to end through real turns:
//   (a) the loss, landed late then the next prompt; (b) the wedge, never landed then the next
//   prompt grows the chat file.
// - `n15_c30`..`n15_c36` drive each reconcile case on a captured projection.
// - The landed-then-compaction wedge is open and ignored.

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
    memory_matches_chat_file: bool,
    pending_after: bool,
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
                let memory_jsonl = xai_chat_state::persistence::native::history_jsonl(
                    &session.actor.chat_state_handle.get_conversation().await,
                )
                .unwrap();
                let pending_after = session
                    .actor
                    .chat_state_handle
                    .native_projection_pending()
                    .await
                    .unwrap_or(true);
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
                let chat_bytes = std::fs::read(
                    session
                        .directory
                        .path()
                        .join(crate::session::storage::CHAT_HISTORY_FILE),
                )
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
                        memory_matches_chat_file: memory_jsonl == chat_bytes,
                        pending_after,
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

// ---- Selected traces (formal's shortest counterexamples) ----

/// Trace (a), the loss: the refused projection lands late, the next prompt is appended, and the
/// next Selected registration reconciles. Memory keeps the prompt and equals the chat file, and
/// the turn proceeds. Also kills M-c31 (drop pending at the Indeterminate refusal): without the
/// pending record, memory stays the staged `before` while the chat file holds the after image.
#[test]
fn n15_trace_a_landed_late_then_next_prompt_keeps_memory_and_chat_file_equal() {
    let observed = n15_refused_then_next(false, false);
    assert_eq!(
        observed.refused_code, "native_history_compound_refused",
        "setup: the continuation was refused: {observed:?}"
    );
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
    assert!(
        observed.memory_matches_chat_file,
        "memory and the chat file disagree after reconcile: {observed:?}"
    );
    assert_eq!(observed.next_code, "", "the next turn was refused: {observed:?}");
    assert!(!observed.pending_after, "the projection is still pending: {observed:?}");
}

/// Trace (b), the wedge: the refused projection never lands and the next prompt grows the chat
/// file. Neither the next registration nor a later one is refused by the stale pending record.
#[test]
fn n15_trace_b_never_landed_grown_chat_file_does_not_wedge_selected_registration() {
    let observed = n15_refused_then_next(true, true);
    assert_eq!(
        observed.refused_code, "native_history_compound_refused",
        "setup: the continuation was refused: {observed:?}"
    );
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
    assert!(
        observed.memory_has_next_prompt && observed.memory_matches_chat_file,
        "memory lost the next prompt or disagrees with the chat file: {observed:?}"
    );
    assert!(!observed.pending_after, "the projection is still pending: {observed:?}");
}

// ---- reconcile cases c30-c36 on a captured projection ----
//
// `native_projection_disk_fixture` refuses a Selected projection before it reaches disk, so the
// actor holds it pending and memory is its staged `before`. "Landed late" sends the same staged
// write to the real persistence worker afterwards; "never landed" leaves it unsent.

const N15_PROMPT: &str = "n15 next prompt after the refused projection";

fn n15_jsonl(items: &[ConversationItem]) -> Vec<u8> {
    xai_chat_state::persistence::native::history_jsonl(items).unwrap()
}

fn n15_chat_file(fixture: &NativeProjectionDiskFixture) -> std::path::PathBuf {
    fixture
        .directory
        .path()
        .join(crate::session::storage::CHAT_HISTORY_FILE)
}

fn n15_chat_bytes(fixture: &NativeProjectionDiskFixture) -> Vec<u8> {
    std::fs::read(n15_chat_file(fixture)).unwrap_or_default()
}

async fn n15_memory(fixture: &NativeProjectionDiskFixture) -> Vec<ConversationItem> {
    fixture.session.actor.chat_state_handle.get_conversation().await
}

async fn n15_pending(fixture: &NativeProjectionDiskFixture) -> bool {
    fixture
        .session
        .actor
        .chat_state_handle
        .native_projection_pending()
        .await
        .expect("chat-state actor is alive")
}

fn n15_before_items(fixture: &NativeProjectionDiskFixture) -> usize {
    fixture.write.commit.before.boundary.items as usize
}

fn n15_after_items(fixture: &NativeProjectionDiskFixture) -> Vec<ConversationItem> {
    xai_chat_state::persistence::native::strict_history_jsonl(&fixture.write.image_bytes).unwrap()
}

/// The fixture after the refusal: the projection is pending and memory is its staged `before`.
async fn n15_refused_fixture() -> (NativeProjectionDiskFixture, Vec<ConversationItem>) {
    let fixture = native_projection_disk_fixture().await;
    assert!(n15_pending(&fixture).await, "setup: the refused projection is pending");
    let before = n15_memory(&fixture).await;
    assert_eq!(
        xai_chat_state::persistence::native::history_boundary(&before).unwrap(),
        fixture.write.commit.before.boundary,
        "setup: memory is the staged before"
    );
    assert_eq!(
        n15_chat_bytes(&fixture),
        n15_jsonl(&before),
        "setup: the chat file is the staged before"
    );
    assert_ne!(
        fixture.write.image_bytes.as_ref(),
        n15_jsonl(&before).as_slice(),
        "setup: the projection changes history"
    );
    (fixture, before)
}

/// Land the refused projection late, through the real persistence worker.
async fn n15_land_late(fixture: &NativeProjectionDiskFixture) {
    fixture
        .fifo_projection_ack(fixture.write.clone())
        .await
        .expect("the refused projection lands late");
    assert_eq!(
        n15_chat_bytes(fixture),
        fixture.write.image_bytes.to_vec(),
        "setup: the late landing materialized the after image"
    );
}

/// Append `items` through the actor (memory and chat file) and flush them to disk.
async fn n15_append(fixture: &NativeProjectionDiskFixture, items: Vec<ConversationItem>) {
    for item in items {
        fixture
            .session
            .actor
            .chat_state_handle
            .push_user_messages_batch_and_ack(vec![item])
            .await
            .unwrap();
    }
    fixture.fifo_flush().await;
}

/// Replace the conversation the way compaction does and wait until the rewrite reached the
/// persistence worker.
async fn n15_compact(fixture: &NativeProjectionDiskFixture, items: Vec<ConversationItem>) {
    fixture
        .session
        .actor
        .chat_state_handle
        .replace_conversation_for_compaction(items);
    let _ = n15_memory(fixture).await;
    fixture.fifo_flush().await;
}

fn n15_domain(fixture: &NativeProjectionDiskFixture) -> xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    NativeReplayDomain {
        backend: xai_grok_sampling_types::ApiBackend::Messages,
        dialect: NativeReplayDialect::Messages,
        model: "u5a".into(),
        row: "u5a".into(),
        provider: "offline".into(),
        deployment: "loopback".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", fixture.server.url()),
        principal: "nonsecret-fixture".into(),
    }
}

/// One Selected owner registration (it reconciles first, `actor/mod.rs:1257`).
async fn n15_register(
    fixture: &NativeProjectionDiskFixture,
    request: &str,
) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable> {
    let actor = &fixture.session.actor;
    actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let owner = actor
        .chat_state_handle
        .register_native_history_owner(
            actor.session_id_string(),
            request.into(),
            n15_domain(fixture),
            xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner::OwningPrimary,
            actor.session_turn_active.clone(),
        )
        .await;
    owner.map(drop)
}

fn n15_local<F: std::future::Future<Output = ()>>(test: F) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(tokio::task::LocalSet::new().run_until(test));
}

/// c30: never landed, the next prompt is persisted, and the next Selected registration clears
/// the pending projection without adopting it and proceeds. Kills M-c30.
#[test]
fn n15_c30_never_landed_next_registration_clears_pending_and_proceeds() {
    n15_local(async {
        let (fixture, before) = n15_refused_fixture().await;
        let prompt = ConversationItem::user(N15_PROMPT);
        n15_append(&fixture, vec![prompt.clone()]).await;
        let mut expected = before.clone();
        expected.push(prompt);
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&expected), "setup: the prompt grew the chat file");
        let registered = n15_register(&fixture, "n15-c30").await;
        assert_eq!(registered, Ok(()), "the next Selected registration was refused");
        assert!(!n15_pending(&fixture).await, "the superseded projection is still pending");
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&expected), "memory is not before ++ prompt");
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
    });
}

/// c31: landed late with nothing after it. Reconcile adopts the after image once.
#[test]
fn n15_c31_landed_late_alone_adopts_the_after_image() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let reconciled = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert_eq!(reconciled, Ok(()));
        assert!(!n15_pending(&fixture).await, "the landed projection is still pending");
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), fixture.write.image_bytes.to_vec(), "memory is not the after image");
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
    });
}

/// c32: landed late, then the chat file diverges from after ++ memory's later items. Reconcile
/// refuses, keeps the projection pending, and changes neither memory nor the chat file. Leg 1
/// rewrites the later item on disk with the same item count (kills M-c33, a count-only suffix
/// check); leg 2 adds an item memory lacks.
#[test]
fn n15_c32_landed_late_divergent_chat_file_refuses_and_keeps_pending() {
    n15_local(async {
        for leg in ["rewritten suffix item", "extra disk item"] {
            let (fixture, before) = n15_refused_fixture().await;
            n15_land_late(&fixture).await;
            let prompt = ConversationItem::user(N15_PROMPT);
            n15_append(&fixture, vec![prompt.clone()]).await;
            let mut disk = fixture.write.image_bytes.to_vec();
            match leg {
                "rewritten suffix item" => {
                    disk.extend(n15_jsonl(&[ConversationItem::user("n15 rewritten on disk")]))
                }
                _ => {
                    disk.extend(n15_jsonl(&[prompt.clone()]));
                    disk.extend(n15_jsonl(&[ConversationItem::user("n15 only on disk")]));
                }
            }
            std::fs::write(n15_chat_file(&fixture), &disk).unwrap();
            let reconciled = fixture
                .session
                .actor
                .chat_state_handle
                .reconcile_native_history_projection()
                .await;
            assert!(reconciled.is_err(), "{leg}: a divergent chat file was reconciled");
            assert!(n15_pending(&fixture).await, "{leg}: the projection was dropped");
            let mut expected = before.clone();
            expected.push(prompt);
            assert_eq!(
                n15_jsonl(&n15_memory(&fixture).await),
                n15_jsonl(&expected),
                "{leg}: memory changed"
            );
            assert_eq!(n15_chat_bytes(&fixture), disk, "{leg}: the chat file was rewritten");
        }
    });
}

/// c33: landed late, then the next prompt is persisted. Reconcile adopts after ++ prompt; memory
/// ends with the prompt and equals the chat file. Kills M-c30.
#[test]
fn n15_c33_landed_late_then_next_prompt_rebases_onto_the_prompt() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let prompt = ConversationItem::user(N15_PROMPT);
        n15_append(&fixture, vec![prompt.clone()]).await;
        let mut expected = n15_after_items(&fixture);
        expected.push(prompt);
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&expected), "setup: the chat file is after ++ prompt");
        let reconciled = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert_eq!(reconciled, Ok(()));
        assert!(!n15_pending(&fixture).await, "the landed projection is still pending");
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&expected), "memory is not after ++ prompt");
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
        assert_eq!(n15_register(&fixture, "n15-c33").await, Ok(()), "the next registration was refused");
    });
}

/// c34: landed late, then the prompt, an interjection and a monitor reminder. All three survive
/// in order after the after image.
#[test]
fn n15_c34_landed_late_then_prompt_interjection_and_reminder_survive_in_order() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let later = vec![
            ConversationItem::user(N15_PROMPT),
            ConversationItem::user("n15 interjection drained at the safe point"),
            ConversationItem::system_reminder(xai_grok_tools::reminders::wrap_reminder(
                "n15 monitor event",
            )),
        ];
        n15_append(&fixture, later.clone()).await;
        let mut expected = n15_after_items(&fixture);
        expected.extend(later);
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&expected), "setup: the chat file is after ++ later");
        let reconciled = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert_eq!(reconciled, Ok(()));
        assert!(!n15_pending(&fixture).await, "the landed projection is still pending");
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&expected), "memory is not after ++ later, in order");
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
    });
}

/// c35: landed late, then compaction replaced history. No adopt, the projection stays pending,
/// memory keeps the compacted history (the remaining gap). Leg 1 compacts memory and the chat
/// file. Leg 2 loses the compaction's disk write and compacts to `before.items` summary items
/// plus the prompt, so the chat file is still after ++ prompt and only the memory-prefix guard
/// refuses (kills M-c32).
#[test]
fn n15_c35_landed_late_then_compaction_does_not_adopt() {
    n15_local(async {
        for lost_write in [false, true] {
            let (fixture, _) = n15_refused_fixture().await;
            n15_land_late(&fixture).await;
            let prompt = ConversationItem::user(N15_PROMPT);
            n15_append(&fixture, vec![prompt.clone()]).await;
            let mut compacted: Vec<ConversationItem> = if lost_write {
                (0..n15_before_items(&fixture))
                    .map(|index| ConversationItem::user(format!("n15 compacted summary {index}")))
                    .collect()
            } else {
                vec![ConversationItem::user("n15 compacted summary")]
            };
            compacted.push(prompt.clone());
            fixture
                .session
                .drop_chat_replace
                .store(lost_write, std::sync::atomic::Ordering::SeqCst);
            n15_compact(&fixture, compacted.clone()).await;
            let mut after_prompt = n15_after_items(&fixture);
            after_prompt.push(prompt.clone());
            let disk = n15_chat_bytes(&fixture);
            if lost_write {
                assert_eq!(disk, n15_jsonl(&after_prompt), "setup: the compaction write was lost");
            } else {
                assert_eq!(disk, n15_jsonl(&compacted), "setup: compaction rewrote the chat file");
            }
            let reconciled = fixture
                .session
                .actor
                .chat_state_handle
                .reconcile_native_history_projection()
                .await;
            assert!(reconciled.is_err(), "lost_write={lost_write}: adopted over compaction");
            assert!(n15_pending(&fixture).await, "lost_write={lost_write}: the projection was dropped");
            assert_eq!(
                n15_jsonl(&n15_memory(&fixture).await),
                n15_jsonl(&compacted),
                "lost_write={lost_write}: memory lost the compaction"
            );
            assert_eq!(n15_chat_bytes(&fixture), disk, "lost_write={lost_write}: the chat file was rewritten");
        }
    });
}

/// c36: never landed, the next prompt is persisted. Reconcile clears the pending projection and
/// keeps the prompt; nothing is adopted. Kills M-c30.
#[test]
fn n15_c36_never_landed_reconcile_clears_pending_and_keeps_the_prompt() {
    n15_local(async {
        let (fixture, before) = n15_refused_fixture().await;
        let prompt = ConversationItem::user(N15_PROMPT);
        n15_append(&fixture, vec![prompt.clone()]).await;
        let reconciled = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert_eq!(reconciled, Ok(()));
        assert!(!n15_pending(&fixture).await, "the superseded projection is still pending");
        let mut expected = before;
        expected.push(prompt);
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&expected), "memory is not before ++ prompt");
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&expected), "the chat file was rewritten");
    });
}

/// Open (n15-compaction, not fixed): landed late, then compaction. Selected registration should
/// not stay refused until restart; today the pending projection is kept and every registration
/// refuses. RED until formal settles the design.
#[test]
#[ignore = "n15-compaction: pending formal"]
fn n15_compaction_after_late_landing_does_not_wedge_selected_registration() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let prompt = ConversationItem::user(N15_PROMPT);
        n15_append(&fixture, vec![prompt.clone()]).await;
        let compacted = vec![ConversationItem::user("n15 compacted summary"), prompt];
        n15_compact(&fixture, compacted.clone()).await;
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&compacted), "setup: compaction rewrote the chat file");
        for attempt in ["n15-compaction-1", "n15-compaction-2"] {
            assert_eq!(n15_register(&fixture, attempt).await, Ok(()), "{attempt}: registration refused");
        }
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
        assert_eq!(
            n15_jsonl(&n15_memory(&fixture).await),
            n15_jsonl(&compacted),
            "memory lost the compaction"
        );
    });
}
