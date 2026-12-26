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
// - `n15_trace_rewrite_*` drive the rewrites of memory's `before` prefix: a compaction whose
//   chat replace failed, a compaction after the late landing (the wedge), and the retained prune
//   on a user push.
// - `n15_rewrite_*` cover the flush gate of the rewrite path and the registration after an
//   adopted projection plus compaction.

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
    let (session, _) = NativeHistorySession::open_with_events(
        server,
        0,
        NativeAckPolicy::Pass,
        None,
        false,
        Some(super::support::approve_permission_prompts),
    )
    .await;
    let actor = session.actor.clone();
    let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
    sampling.supports_search_tool = true;
    sampling.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
    actor.chat_state_handle.update_sampling_config(sampling);
    let mut entry = super::support::entry_with_search_flag("test", true);
    entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    entry.info.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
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
    /// Times the reconcile logged "native projection rebased onto later items" during the run.
    rebase_logs: usize,
}

/// Refuse a Selected continuation with a projection write that holds the storage lock past both
/// acknowledgement waits and then fails. The actor's second attempt is queued behind it in the
/// serial persistence worker and lands once the first fails, after the refusal: the write lands
/// late. With `never_land`, every projection write fails until the next prompt starts, so the
/// pending projection never lands while the next prompt grows the chat file. With `third_turn`,
/// one more prompt runs afterwards.
fn n15_refused_then_next(never_land: bool, third_turn: bool) -> N15Reconcile {
    let rebase_logs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = rebase_logs.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            let capture = N15TraceCapture::default();
            let dispatch = n15_trace_capture_dispatch(&capture);
            tracing::dispatcher::with_default(&dispatch, move || {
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
                // Another reconcile fixture can first hit the shared log site
                // on a thread without a subscriber while this write is held.
                tracing::callsite::rebuild_interest_cache();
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
                        rebase_logs: 0,
                    })
                    .unwrap();
                drop(session);
            });
            counted.store(
                n15_rebase_log_count(&capture),
                std::sync::atomic::Ordering::SeqCst,
            );
            });
        });
    });
    let mut observed = receiver.recv().unwrap();
    observed.rebase_logs = rebase_logs.load(std::sync::atomic::Ordering::SeqCst);
    eprintln!("N15_RECONCILE never_land={never_land} {observed:?}");
    observed
}

/// Captures the tracing output of one test thread. The session's chat-state actor runs as a
/// `tokio::spawn` task on the same current-thread runtime, so its reconcile logs land here too.
#[derive(Clone, Default)]
struct N15TraceCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for N15TraceCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for N15TraceCapture {
    type Writer = N15TraceCapture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn n15_trace_capture_dispatch(capture: &N15TraceCapture) -> tracing::Dispatch {
    use tracing_subscriber::layer::SubscriberExt;
    tracing::Dispatch::new(
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .without_time()
                .with_ansi(false)
                .with_writer(capture.clone()),
        ),
    )
}

/// The production log `reconcile_moved_native_projection` writes on its rebase branch, right
/// before it adopts after ++ later (xai-chat-state actor/mod.rs). The end state of the two
/// end-to-end tests is the same when the whole reconcile is a no-op, so this log is what shows
/// the next registration reconciled the landed projection onto the later prompt.
const N15_REBASE_LOG: &str = "native projection rebased onto later items";

fn n15_rebase_log_count(capture: &N15TraceCapture) -> usize {
    String::from_utf8_lossy(&capture.0.lock().unwrap())
        .matches(N15_REBASE_LOG)
        .count()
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
    assert_eq!(
        observed.rebase_logs, 1,
        "the next registration did not reconcile the landed projection onto the later prompt: {observed:?}"
    );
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

/// Guard 3 (memory's `before` prefix rewritten under a landed projection) is unreachable when
/// prefix rewrites are compounds; reconcile counts a defect if it ever trips.
fn n15_assert_no_defect() {
    assert_eq!(
        xai_chat_state::persistence::native::DEFECT_LOG_COUNT
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "reconcile logged a guard-3 defect"
    );
}

fn n15_after_items(fixture: &NativeProjectionDiskFixture) -> Vec<ConversationItem> {
    xai_chat_state::persistence::native::strict_history_jsonl(&fixture.write.image_bytes).unwrap()
}

/// The fixture after the refusal: the projection is pending and memory is its staged `before`.
async fn n15_refused_fixture() -> (NativeProjectionDiskFixture, Vec<ConversationItem>) {
    n15_refused_fixture_on(native_projection_disk_fixture().await).await
}

/// `n15_refused_fixture` for a refused projection that rewrites history: the owning turn runs on
/// another model than the source turn, so the projection demotes the source turn's native
/// items and its after image differs from `before`.
async fn n15_refused_demoting_fixture() -> (NativeProjectionDiskFixture, Vec<ConversationItem>) {
    let fixture =
        native_projection_disk_fixture_with_owner_model(Vec::new(), Vec::new(), "u5b").await;
    let (fixture, before) = n15_refused_fixture_on(fixture).await;
    assert_ne!(
        n15_jsonl(&before),
        fixture.write.image_bytes.to_vec(),
        "setup: the after image differs from the staged before"
    );
    (fixture, before)
}

async fn n15_refused_fixture_on(
    fixture: NativeProjectionDiskFixture,
) -> (NativeProjectionDiskFixture, Vec<ConversationItem>) {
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
    (fixture, before)
}

fn n15_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// What a reopen reads back: the chat file and the disk checkpoint, which must describe `memory`.
async fn n15_assert_reopen_matches(fixture: &NativeProjectionDiskFixture, memory: &[ConversationItem], why: &str) {
    let (respond_to, read) = tokio::sync::oneshot::channel();
    fixture
        .session
        .chat_proxy
        .send(PersistenceMsg::ReadNativeHistory { respond_to })
        .unwrap();
    let read = read.await.unwrap().unwrap();
    let reopened = xai_chat_state::persistence::native::strict_history_jsonl(&n15_chat_bytes(fixture)).unwrap();
    assert_eq!(n15_jsonl(&reopened), n15_jsonl(memory), "{why}: a reopen reads other history than memory");
    let checkpoint = read.checkpoint.expect("the disk checkpoint exists");
    assert!(
        checkpoint.matches_history(&reopened).is_ok(),
        "{why}: the disk checkpoint does not describe the reopened history"
    );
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
    n15_domain_on_model(fixture, "u5a")
}

fn n15_domain_on_model(fixture: &NativeProjectionDiskFixture, model: &str) -> xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    NativeReplayDomain {
        backend: xai_grok_sampling_types::ApiBackend::Messages,
        dialect: NativeReplayDialect::Messages,
        model: model.into(),
        row: model.into(),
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
    n15_register_on_model(fixture, request, "u5a").await
}

async fn n15_register_on_model(
    fixture: &NativeProjectionDiskFixture,
    request: &str,
    model: &str,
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
            n15_domain_on_model(fixture, model),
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
        .block_on(tokio::task::LocalSet::new().run_until(Box::pin(test)));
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

/// c32: landed late, then an outside writer makes the chat file diverge from after ++ memory's
/// later items. Reconcile re-derives memory from the chat file and the disk checkpoint, as a
/// restart would (C32=rederive), clears the pending record, leaves the chat file alone, and the
/// next Selected registration proceeds. Leg 1 rewrites the later item on disk with the same item
/// count (a count-only suffix check would adopt memory's item); leg 2 adds an item memory lacks.
#[test]
fn n15_c32_landed_late_divergent_chat_file_rederives_memory_from_the_chat_file() {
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
            assert_eq!(reconciled, Ok(()), "{leg}: reconcile refused");
            assert!(!n15_pending(&fixture).await, "{leg}: the projection is still pending");
            assert_eq!(
                n15_jsonl(&n15_memory(&fixture).await),
                disk,
                "{leg}: memory is not the changed chat file"
            );
            assert_eq!(n15_chat_bytes(&fixture), disk, "{leg}: the chat file was rewritten");
            assert_eq!(
                n15_register(&fixture, "n15-c32").await,
                Ok(()),
                "{leg}: the next registration was refused"
            );
            let _ = &before;
            n15_assert_no_defect();
        }
    });
}

/// c33: landed late, then the next prompt is persisted. Reconcile adopts after ++ prompt; memory
/// ends with the prompt and equals the chat file. Kills M-c30.
#[test]
fn n15_c33_c39_landed_late_then_next_prompt_rebases_onto_the_prompt() {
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

/// c40: landed late, a projection that rewrites history (the owning turn demotes the source turn's
/// native items), then the next prompt. Memory holds `before ++ prompt`, the chat file holds
/// `after ++ prompt`, and the two differ, so only adopting `after ++ later` converges them. Asserts
/// the end state first (memory, chat file, disk checkpoint, reopen), the pending flag last. Kills
/// the rebase-branch adopt (M1) and its memory install (M1c) through end-state asserts.
#[test]
fn n15_c40_landed_late_rewriting_projection_then_prompt_adopts_after_and_prompt() {
    n15_local(async {
        for via in ["reconcile", "registration"] {
            let (fixture, _) = n15_refused_demoting_fixture().await;
            n15_land_late(&fixture).await;
            let prompt = ConversationItem::user(N15_PROMPT);
            n15_append(&fixture, vec![prompt.clone()]).await;
            let mut expected = n15_after_items(&fixture);
            expected.push(prompt);
            assert_eq!(n15_text(&n15_chat_bytes(&fixture)), n15_text(&n15_jsonl(&expected)), "{via}: setup: the chat file is after ++ prompt");
            assert_ne!(
                n15_jsonl(&n15_memory(&fixture).await),
                n15_chat_bytes(&fixture),
                "{via}: setup: memory (before ++ prompt) differs from the chat file"
            );
            if via == "reconcile" {
                let reconciled = fixture
                    .session
                    .actor
                    .chat_state_handle
                    .reconcile_native_history_projection()
                    .await;
                assert_eq!(reconciled, Ok(()), "{via}: reconcile refused");
            } else {
                assert_eq!(n15_register_on_model(&fixture, "n15-c40", "u5b").await, Ok(()), "{via}: the registration was refused");
            }
            let memory = n15_memory(&fixture).await;
            assert_eq!(n15_text(&n15_jsonl(&memory)), n15_text(&n15_jsonl(&expected)), "{via}: memory is not after ++ prompt");
            assert_eq!(n15_text(&n15_chat_bytes(&fixture)), n15_text(&n15_jsonl(&expected)), "{via}: the chat file is not after ++ prompt");
            n15_assert_reopen_matches(&fixture, &memory, via).await;
            assert!(!n15_pending(&fixture).await, "{via}: the landed projection is still pending");
            n15_assert_no_defect();
        }
    });
}

/// c41: as c40, then a second prompt after the reconcile. It appends to memory and the chat file
/// on top of the adopted after image, and a reopen still reads memory.
#[test]
fn n15_c41_landed_late_rewriting_projection_then_two_prompts_stay_equal_across_a_reopen() {
    n15_local(async {
        let (fixture, _) = n15_refused_demoting_fixture().await;
        n15_land_late(&fixture).await;
        let first = ConversationItem::user(N15_PROMPT);
        n15_append(&fixture, vec![first.clone()]).await;
        let reconciled = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert_eq!(reconciled, Ok(()));
        let second = ConversationItem::user("n15 second prompt after the reconcile");
        n15_append(&fixture, vec![second.clone()]).await;
        let mut expected = n15_after_items(&fixture);
        expected.extend([first, second]);
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_text(&n15_jsonl(&memory)), n15_text(&n15_jsonl(&expected)), "memory is not after ++ both prompts");
        assert_eq!(n15_text(&n15_chat_bytes(&fixture)), n15_text(&n15_jsonl(&expected)), "the chat file is not after ++ both prompts");
        n15_assert_reopen_matches(&fixture, &memory, "two prompts").await;
        assert!(!n15_pending(&fixture).await, "the landed projection is still pending");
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

// ---- rewrites of memory's `before` prefix while the projection is pending ----

/// Rewrite trace, failed replace: landed late, the prompt, then a compaction whose write fails
/// (the compound's image write meets other bytes, after the reconcile it runs first). Memory holds the compacted image, the chat file the after
/// image and the prompt. Reconcile must not adopt the after image over memory; it re-derives
/// memory from the chat file, as a restart would, and drops the pending record. Kills
/// M-clear-first (drop pending before re-deriving: memory and the chat file stay apart).
#[test]
fn n15_trace_rewrite_failed_replace_rederives_memory_from_the_chat_file() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let prompt = ConversationItem::user(N15_PROMPT);
        n15_append(&fixture, vec![prompt.clone()]).await;
        let compacted = vec![ConversationItem::user("n15 compacted summary"), prompt.clone()];
        let image = n15_native_history_dir(fixture.directory.path()).join("history").join(format!(
            "{}.jsonl",
            xai_chat_state::persistence::native::digest(&n15_jsonl(&compacted))
        ));
        std::fs::write(&image, b"n15 not the image").unwrap();
        n15_compact(&fixture, compacted.clone()).await;
        std::fs::remove_file(&image).unwrap();
        let mut on_disk = n15_after_items(&fixture);
        on_disk.push(prompt);
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&on_disk), "setup: the compaction write was lost");
        // Under split the compaction is a compound and memory takes it only once it commits.
        assert_ne!(n15_jsonl(&n15_memory(&fixture).await), n15_jsonl(&compacted), "setup: memory took a compaction that never committed");
        let reconciled = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert_eq!(reconciled, Ok(()));
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&on_disk), "memory is not what the chat file holds");
    });
}

/// Rewrite trace, the wedge: landed late, the prompt, then a compaction. The compaction is a
/// compound whose CAS on the authority is stale while the landed projection is pending, so it
/// reconciles the pending record first (the rebase onto the prompt) and then commits on the
/// rebased history. Later Selected registrations are not refused, nothing is pending, and memory
/// equals the chat file.
#[test]
fn n15_c38_trace_rewrite_landed_then_compaction_reconciles_first_and_does_not_wedge_selected_registration() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let prompt = ConversationItem::user(N15_PROMPT);
        n15_append(&fixture, vec![prompt.clone()]).await;
        let compacted = vec![ConversationItem::user("n15 compacted summary"), prompt.clone()];
        n15_compact(&fixture, compacted.clone()).await;
        let _ = prompt;
        let expected = compacted.clone();
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&expected), "setup: the compaction committed after the reconcile");
        let mut refusals = Vec::new();
        for attempt in ["n15-rewrite-1", "n15-rewrite-2"] {
            if let Err(reason) = n15_register(&fixture, attempt).await {
                refusals.push((attempt, reason));
            }
        }
        assert!(refusals.is_empty(), "Selected registration refused: {refusals:?}");
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&expected), "memory lost the compaction");
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
        n15_assert_no_defect();
    });
}

/// Rewrite trace, retained prune: an old tool result sits in the staged `before`. Landed late,
/// then the next user push crosses the hard-clear age (`prune_retained_conversation`). The prune
/// is a compound whose CAS is stale while the landed projection is pending, so it is deferred.
/// Reconcile rebases onto the prompt, the pending record clears, memory equals the chat file, and
/// the next registration is not refused.
#[test]
fn n15_c37_trace_rewrite_prune_on_push_is_deferred_and_keeps_the_prompt() {
    n15_local(async {
        let mut prefix = vec![
            ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
                namespace: None,
                id: "n15_old_call".into(),
                name: "alpha__lookup".into(),
                arguments: "{}".into(),
            }]),
            ConversationItem::tool_result("n15_old_call", "n15 old tool output"),
        ];
        prefix.extend((0..12).map(|turn| ConversationItem::user(format!("n15 old turn {turn}"))));
        let fixture = native_projection_disk_fixture_with_prefix(prefix).await;
        assert!(n15_pending(&fixture).await, "setup: the refused projection is pending");
        let before = n15_memory(&fixture).await;
        assert_eq!(
            xai_chat_state::persistence::native::history_boundary(&before).unwrap(),
            fixture.write.commit.before.boundary,
            "setup: memory is the staged before"
        );
        assert!(
            String::from_utf8_lossy(&n15_jsonl(&before)).contains("n15 old tool output"),
            "setup: the old tool result is in before"
        );
        n15_land_late(&fixture).await;
        for _ in 0..20 {
            fixture.session.actor.chat_state_handle.increment_prompt_index();
        }
        n15_append(&fixture, vec![ConversationItem::user(N15_PROMPT)]).await;
        let mut expected = n15_after_items(&fixture);
        expected.push(ConversationItem::user(N15_PROMPT));
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&expected), "setup: the prune was deferred");
        let reconciled = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert_eq!(reconciled, Ok(()));
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&expected), "memory is not after ++ prompt");
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
        assert_eq!(n15_register(&fixture, "n15-prune").await, Ok(()), "the next registration was refused");
        n15_assert_no_defect();
    });
}

/// Flush gate: landed late, then the prompt's append failed before reaching the chat file.
/// Reading the chat file as is would miss the prompt, so reconcile refuses while a prior append
/// failure is outstanding and memory keeps the prompt. Kills M-no-flush (read the chat file
/// without the flush that reports prior append failures). (Under split the compaction this setup
/// used to run first was deferred, a no-op; since the deferral-gap fix it reconciles and commits,
/// so it is no longer part of the setup.)
#[test]
fn n15_rewrite_flush_gate_failed_append_keeps_the_prompt() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let chat = n15_chat_file(&fixture);
        let mode = |bits| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&chat, std::fs::Permissions::from_mode(bits)).unwrap();
        };
        mode(0o400);
        fixture
            .session
            .actor
            .chat_state_handle
            .push_user_messages_batch_and_ack(vec![ConversationItem::user(N15_PROMPT)])
            .await
            .unwrap();
        let _ = n15_memory(&fixture).await;
        // A worker round trip that does not flush, so the append failure stays outstanding.
        let (respond_to, read) = tokio::sync::oneshot::channel();
        fixture
            .session
            .chat_proxy
            .send(PersistenceMsg::ReadNativeHistory { respond_to })
            .unwrap();
        let _ = read.await;
        mode(0o600);
        assert!(
            !String::from_utf8_lossy(&n15_chat_bytes(&fixture)).contains(N15_PROMPT),
            "setup: the prompt's append failed"
        );
        let reconciled = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert!(reconciled.is_err(), "reconciled over a failed append");
        let memory = String::from_utf8_lossy(&n15_jsonl(&n15_memory(&fixture).await)).into_owned();
        assert!(memory.contains(N15_PROMPT), "memory lost the prompt whose append failed");
    });
}

/// Registration after an adopted projection and a compaction (no pending record): does the
/// registration's checkpoint prefix check (`actor/mod.rs:1268-1270`) refuse the compacted memory?
#[test]
fn n15_rewrite_adopted_then_compaction_next_registration_is_not_refused() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        fixture
            .session
            .capture_projection
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            fixture
                .session
                .actor
                .chat_state_handle
                .reconcile_native_history_projection()
                .await,
            Ok(()),
            "setup: the projection was adopted"
        );
        assert!(!n15_pending(&fixture).await, "setup: nothing pending");
        let compacted = vec![
            ConversationItem::user("n15 compacted summary"),
            ConversationItem::user(N15_PROMPT),
        ];
        n15_compact(&fixture, compacted.clone()).await;
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&compacted), "setup: compaction rewrote the chat file");
        assert_eq!(n15_register(&fixture, "n15-adopted-compaction").await, Ok(()), "registration refused");
    });
}

/// Stranded-reminder pop: the refused projection's `before` ends with a length-continue
/// reminder. Landed late, then the next prompt would pop it (`pop_stranded_continue_reminder`).
/// The pop is a compound whose CAS is stale while the landed projection is pending, so it is
/// deferred; after the rebase the reminder is no longer trailing. No refusal, the pending record
/// clears, the prompt survives, and memory equals the chat file.
#[test]
fn n15_rewrite_stranded_reminder_pop_is_deferred_keeps_the_prompt_and_registers() {
    n15_local(async {
        let reminder = "n15 stranded length-continue reminder";
        let fixture = native_projection_disk_fixture_with(
            Vec::new(),
            vec![ConversationItem::length_continue_reminder(reminder)],
        )
        .await;
        assert!(n15_pending(&fixture).await, "setup: the refused projection is pending");
        let before = n15_memory(&fixture).await;
        assert_eq!(
            xai_chat_state::persistence::native::history_boundary(&before).unwrap(),
            fixture.write.commit.before.boundary,
            "setup: memory is the staged before"
        );
        assert!(
            String::from_utf8_lossy(&n15_jsonl(&before[before.len().saturating_sub(1)..]))
                .contains(reminder),
            "setup: before ends with the reminder"
        );
        n15_land_late(&fixture).await;
        n15_append(&fixture, vec![ConversationItem::user(N15_PROMPT)]).await;
        let mut expected = n15_after_items(&fixture);
        expected.push(ConversationItem::user(N15_PROMPT));
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&expected), "setup: the pop was deferred");
        let registered = n15_register(&fixture, "n15-pop").await;
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&expected), "memory is not after ++ prompt");
        assert!(
            String::from_utf8_lossy(&n15_jsonl(&memory)).contains(N15_PROMPT),
            "memory lost the prompt"
        );
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
        assert_eq!(registered, Ok(()), "the next Selected registration was refused");
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
        n15_assert_no_defect();
    });
}

/// Integrity repair on push: landed late, then an assistant tool call with no result, then the
/// next prompt. The push repairs the dangling call (`ensure_conversation_integrity_with_reason`
/// inserts a stamped synthetic result) and replaces the chat file; the `before` prefix is
/// untouched. The call, its synthetic result and the prompt all survive reconcile, memory equals
/// the chat file, and the next Selected registration is not refused.
#[test]
fn n15_rewrite_dangling_call_repair_on_push_keeps_the_suffix_and_registers() {
    n15_local(async {
        let (fixture, before) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        fixture
            .session
            .actor
            .chat_state_handle
            .push_assistant_response(ConversationItem::assistant_tool_calls(vec![
                xai_grok_sampling_types::ToolCall {
                    namespace: None,
                    id: "n15_dangling_call".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
            ]));
        n15_append(&fixture, vec![ConversationItem::user(N15_PROMPT)]).await;
        let repaired = n15_memory(&fixture).await;
        assert_eq!(
            xai_chat_state::persistence::native::history_boundary(&repaired[..before.len()]).unwrap(),
            fixture.write.commit.before.boundary,
            "setup: the before prefix is untouched"
        );
        let suffix = &repaired[before.len()..];
        assert!(
            suffix.len() == 3
                && matches!(suffix[1], ConversationItem::ToolResult(_))
                && String::from_utf8_lossy(&n15_jsonl(&suffix[2..])).contains(N15_PROMPT),
            "setup: the push repaired the dangling call: {suffix:?}"
        );
        let mut on_disk = n15_after_items(&fixture);
        on_disk.extend_from_slice(suffix);
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&on_disk), "setup: the chat file is after ++ the repaired suffix");
        let registered = n15_register(&fixture, "n15-repair").await;
        let memory = n15_memory(&fixture).await;
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&on_disk), "memory is not after ++ the repaired suffix");
        assert_eq!(n15_jsonl(&memory), n15_chat_bytes(&fixture), "memory and the chat file disagree");
        assert_eq!(registered, Ok(()), "the next Selected registration was refused");
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
    });
}

/// Re-append after a failed append (kills M4, rebase without the re-append): landed late, then
/// the prompt's append fails (the worker latches the error). The first reconcile refuses once on
/// the flush that reports it; the next registration rebases onto the prompt and appends it
/// again, so memory and the chat file are after ++ prompt and nothing stays pending.
#[test]
fn n15_split_failed_append_is_reappended_by_the_rebase() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let chat = n15_chat_file(&fixture);
        let mode = |bits| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&chat, std::fs::Permissions::from_mode(bits)).unwrap();
        };
        mode(0o400);
        fixture
            .session
            .actor
            .chat_state_handle
            .push_user_messages_batch_and_ack(vec![ConversationItem::user(N15_PROMPT)])
            .await
            .unwrap();
        let _ = n15_memory(&fixture).await;
        let (respond_to, read) = tokio::sync::oneshot::channel();
        fixture
            .session
            .chat_proxy
            .send(PersistenceMsg::ReadNativeHistory { respond_to })
            .unwrap();
        let _ = read.await;
        mode(0o600);
        assert!(
            !String::from_utf8_lossy(&n15_chat_bytes(&fixture)).contains(N15_PROMPT),
            "setup: the prompt's append failed"
        );
        let first = fixture
            .session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await;
        assert!(first.is_err(), "setup: the flush reports the failed append once");
        let registered = n15_register(&fixture, "n15-reappend").await;
        let mut expected = n15_after_items(&fixture);
        expected.push(ConversationItem::user(N15_PROMPT));
        let memory = n15_memory(&fixture).await;
        assert_eq!(registered, Ok(()), "the registration after the flush refusal was refused");
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
        assert_eq!(n15_jsonl(&memory), n15_jsonl(&expected), "memory is not after ++ prompt");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&expected), "the prompt was not appended again");
        n15_assert_no_defect();
    });
}

/// A compound rewrite whose write fails before its commit point (kills M1, memory and its
/// checkpoint installed before the rewrite lands): with nothing pending, a compaction's image
/// write fails. Memory keeps the uncompacted history, which is what the chat file and the disk
/// checkpoint still hold, and the next registration is not refused. The next compaction, with
/// the fault gone, commits and memory takes it.
#[test]
fn n15_split_failed_rewrite_write_leaves_memory_on_the_disk_authority() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        fixture
            .session
            .capture_projection
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            fixture
                .session
                .actor
                .chat_state_handle
                .reconcile_native_history_projection()
                .await,
            Ok(()),
            "setup: the projection was adopted"
        );
        assert!(!n15_pending(&fixture).await, "setup: nothing pending");
        let uncompacted = n15_memory(&fixture).await;
        let compacted = vec![
            ConversationItem::user("n15 compacted summary"),
            ConversationItem::user(N15_PROMPT),
        ];
        // The image write meets an immutable file with other bytes and fails before the
        // authority rename.
        let image = n15_native_history_dir(fixture.directory.path()).join("history").join(format!(
            "{}.jsonl",
            xai_chat_state::persistence::native::digest(&n15_jsonl(&compacted))
        ));
        std::fs::write(&image, b"n15 not the image").unwrap();
        n15_compact(&fixture, compacted.clone()).await;
        std::fs::remove_file(&image).unwrap();
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&uncompacted), "setup: the compound write failed");
        assert_eq!(
            n15_jsonl(&n15_memory(&fixture).await),
            n15_jsonl(&uncompacted),
            "memory took a rewrite that never committed"
        );
        assert_eq!(n15_register(&fixture, "n15-failed-rewrite").await, Ok(()), "registration refused");
        n15_compact(&fixture, compacted.clone()).await;
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&compacted), "the retried compaction did not commit");
        assert_eq!(n15_jsonl(&n15_memory(&fixture).await), n15_jsonl(&compacted), "memory lost the retried compaction");
        assert_eq!(n15_register(&fixture, "n15-failed-rewrite-2").await, Ok(()), "registration refused after the retry");
        n15_assert_no_defect();
    });
}


/// Deferral gap (formal HANDOFF-formal-n15-split-impl.md@ece3eff): a landed projection stays
/// pending and no Selected registration follows (a non-Selected turn). The compaction must not
/// defer for as long as the session lives: it reconciles the stale pending record first, then
/// commits, so memory and the chat file take the compaction and nothing stays pending.
#[test]
fn n15_split_stale_pending_compaction_reconciles_without_a_selected_registration() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let prompt = ConversationItem::user(N15_PROMPT);
        n15_append(&fixture, vec![prompt.clone()]).await;
        let compacted = vec![ConversationItem::user("n15 compacted summary"), prompt];
        n15_compact(&fixture, compacted.clone()).await;
        assert!(!n15_pending(&fixture).await, "the stale projection is still pending");
        assert_eq!(n15_jsonl(&n15_memory(&fixture).await), n15_jsonl(&compacted), "memory did not compact");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&compacted), "the chat file did not compact");
        n15_assert_no_defect();
    });
}

// kp-bud: the compaction budget (formal BudgetSample, design (iii)): reconcile before every
// compaction, an acked compaction, a budget gate before every sample, and a visible refuse.

const KP_BUD_PROMPT: &str = "kp-bud prompt over the window";
const KP_BUD_FILLER: &str = "kp-bud filler ";

/// The n15 refused fixture with a system message first (compaction needs one), landed late,
/// plus a user filler that only a compaction removes (a user item, so the token estimate
/// counts it).
async fn kp_bud_fixture() -> NativeProjectionDiskFixture {
    let fixture = native_projection_disk_fixture_with_prefix(vec![ConversationItem::system(
        "kp-bud system",
    )])
    .await;
    assert!(n15_pending(&fixture).await, "setup: the refused projection is pending");
    n15_land_late(&fixture).await;
    fixture
        .session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user(KP_BUD_FILLER.repeat(600)))
        .await;
    fixture.fifo_flush().await;
    fixture
}

/// A summary long enough not to count as degenerate (500 characters at least).
fn kp_bud_summary() -> ScriptedResponse {
    super::length_salvage_tests::messages_stop_sse(
        &"kp-bud compacted summary: the session looked a row up in the catalog. ".repeat(10),
    )
}

/// Set the context window one token under the current estimate. Returns the window.
async fn kp_bud_window_under_estimate(fixture: &NativeProjectionDiskFixture) -> u64 {
    let actor = &fixture.session.actor;
    let estimated = actor.chat_state_handle.get_estimated_total_tokens().await;
    let window = estimated - 1;
    let mut config = actor.chat_state_handle.get_sampling_config().await.unwrap();
    config.context_window = std::num::NonZeroU64::new(window).unwrap();
    actor.chat_state_handle.update_sampling_config(config);
    let _ = actor.chat_state_handle.get_sampling_config().await;
    eprintln!(
        "KP_BUD_SETUP estimated={estimated} window={window} suppressed={}",
        actor.compaction.is_suppressed()
    );
    window
}

struct KpBudTurn {
    outcome: Result<super::types::TurnOutcome, acp::Error>,
    /// Request bodies the turn sent, in order.
    requests: Vec<Value>,
    window: u64,
    tokens_after: u64,
}

impl KpBudTurn {
    /// Requests that sample the turn; the rest carry the summarizer's instruction.
    fn samples(&self) -> Vec<&Value> {
        self.requests.iter().filter(|body| kp_bud_is_sample(body)).collect()
    }
    fn summaries(&self) -> usize {
        self.requests.len() - self.samples().len()
    }
    /// Samples that still carry the filler. The window is under the pre-turn estimate, so
    /// any such sample went out over the window.
    fn over_window_samples(&self) -> usize {
        self.samples()
            .iter()
            .filter(|body| body.to_string().contains(KP_BUD_FILLER))
            .count()
    }
}

fn kp_bud_is_sample(body: &Value) -> bool {
    !body
        .to_string()
        .contains("produce a faithful, concise summary of the conversation")
}

/// Push the prompt, put the window under the estimate, and run one turn; replies are queued
/// for a summary and the sample.
async fn kp_bud_turn(fixture: &NativeProjectionDiskFixture) -> KpBudTurn {
    fixture
        .session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user(KP_BUD_PROMPT))
        .await;
    let window = kp_bud_window_under_estimate(fixture).await;
    kp_bud_run(fixture, window, false).await
}

/// Run one turn under `window`; replies are queued for a summary and the sample.
///
/// `selected` runs the turn as a Selected owner: it registers a native owner after the
/// pre-sampling compaction (`turn.rs` registration, then the refuse-only gate).
async fn kp_bud_run(fixture: &NativeProjectionDiskFixture, window: u64, selected: bool) -> KpBudTurn {
    let actor = &fixture.session.actor;
    fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
    for reply in ["kp-bud turn finished", "kp-bud spare"] {
        fixture.server.enqueue_response(
            "/v1/messages",
            super::length_salvage_tests::messages_stop_sse(reply),
        );
    }
    let seen = fixture.server.request_bodies().len();
    let mut salvage = length_salvage::LengthSalvage::new(None);
    let mut extra = Default::default();
    let run = actor.process_conversation_turn_with_recovery(
        "kp-bud-over-window",
        None,
        None,
        None,
        &mut salvage,
        &mut extra,
    );
    let outcome = if selected {
        actor
            .session_turn_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        super::switch_projection::HISTORY_S3_TEST_DOMAIN
            .scope(
                n15_domain(fixture),
                super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                    xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
                    run,
                ),
            )
            .await
    } else {
        run.await
    };
    let requests = fixture.server.request_bodies()[seen..].to_vec();
    let tokens_after = actor.chat_state_handle.get_estimated_total_tokens().await;
    let turn = KpBudTurn {
        outcome,
        requests,
        window,
        tokens_after,
    };
    eprintln!(
        "KP_BUD requests={} samples={} summaries={} over_window={} window={} tokens_after={} code={:?} message={:?}",
        turn.requests.len(),
        turn.samples().len(),
        turn.summaries(),
        turn.over_window_samples(),
        turn.window,
        turn.tokens_after,
        n15_error_field(&turn.outcome, "code"),
        n15_error_field(&turn.outcome, "message"),
    );
    turn
}

/// The RED of kp-bud, and (a): a landed projection is pending, the disk is slow once (the next
/// reconcile read outlives the actor's 5 s wait), and the history is over the window when the
/// turn starts. The compaction must still land and the turn sample the compacted history;
/// nothing over the window goes out, and the turn is not refused.
#[test]
fn kp_bud_pending_projection_deferred_compaction_does_not_sample_over_the_window() {
    n15_local(async {
        let fixture = kp_bud_fixture().await;
        fixture
            .session
            .stall_next_reconcile_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let turn = kp_bud_turn(&fixture).await;
        assert_eq!(turn.over_window_samples(), 0, "the turn sampled the history over the window");
        assert!(turn.summaries() > 0, "setup: the turn compacted");
        assert_eq!(turn.samples().len(), 1, "the turn did not sample once");
        assert!(
            turn.outcome.is_ok(),
            "the turn was refused although the compaction could land: {:?}",
            n15_error_field(&turn.outcome, "message")
        );
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
    });
}

/// kp-bud (b): a compaction whose rewrite is not acknowledged is a failed compaction, and memory
/// keeps its history.
#[test]
fn kp_bud_unacknowledged_compaction_is_reported_failed() {
    n15_local(async {
        let fixture = kp_bud_fixture().await;
        let actor = &fixture.session.actor;
        let window = kp_bud_window_under_estimate(&fixture).await;
        fixture
            .session
            .fail_native_rewrites
            .store(true, std::sync::atomic::Ordering::SeqCst);
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
        let seen = fixture.server.request_bodies().len();
        let result = actor
            .run_compact_only(
                super::compaction::AutoCompactTriggerInfo {
                    tokens_used: window + 1,
                    context_window: window,
                    percentage: 100,
                    reason_override: None,
                },
                false,
            )
            .await;
        eprintln!(
            "KP_BUD_COMPACT result={result:?} requests={}",
            fixture.server.request_bodies().len() - seen
        );
        assert!(
            fixture.server.request_bodies().len() > seen,
            "setup: the compaction summarized"
        );
        let memory = n15_memory(&fixture).await;
        assert!(
            serde_json::to_string(&memory).unwrap().contains(KP_BUD_FILLER),
            "setup: memory kept its history"
        );
        assert!(result.is_err(), "a compaction that did not commit reported success");
    });
}

/// kp-bud (c), (d): the compaction's rewrite fails and the history stays over the window. The
/// sample is refused with a visible error; nothing over the window is sent.
#[test]
fn kp_bud_failed_compaction_refuses_the_over_window_sample_visibly() {
    n15_local(async {
        let fixture = kp_bud_fixture().await;
        fixture
            .session
            .fail_native_rewrites
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let turn = kp_bud_turn(&fixture).await;
        assert_eq!(turn.over_window_samples(), 0, "the turn sampled the history over the window");
        assert!(turn.outcome.is_err(), "the over-window sample was not refused");
        assert!(
            !n15_error_field(&turn.outcome, "message").is_empty(),
            "the refusal is not visible"
        );
    });
}

/// Send a plain rewrite (no checkpoint write) through the real persistence worker, the way an
/// actor whose memory holds no checkpoint issues it.
async fn n15_plain_rewrite(
    fixture: &NativeProjectionDiskFixture,
    before: &[ConversationItem],
    after: &[ConversationItem],
) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable> {
    let rewrite =
        xai_chat_state::persistence::native::NativeHistoryRewrite::new(before, after, None).unwrap();
    let (respond_to, reply) = tokio::sync::oneshot::channel();
    fixture
        .fifo_sender()
        .send(PersistenceMsg::PersistNativeRewriteAndAck { rewrite, respond_to })
        .unwrap();
    reply.await.unwrap()
}

/// H1 (harness-lead review 6238560505 on #48): the plain guarded replace must not overwrite the
/// chat file under a compound authority. An actor whose bootstrap failed or timed out holds no
/// checkpoint, so memory routes its rewrite as plain (`native_rewrites_are_compound` is false)
/// although storage holds a compound authority memory never read. The storage guard is the only
/// thing left between that rewrite and the compound's chat file.
#[test]
fn n15_h1_plain_replace_does_not_overwrite_a_compound_authority() {
    n15_local(async {
        let (fixture, _) = n15_refused_fixture().await;
        n15_land_late(&fixture).await;
        let on_disk = n15_after_items(&fixture);
        let authority = n15_native_history_dir(fixture.directory.path()).join("authority.json");
        let header: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&authority).unwrap()).unwrap();
        assert_eq!(
            header["record_kind"], "native_compound_commit",
            "setup: storage holds a compound authority"
        );
        let compacted = vec![
            ConversationItem::user("n15 h1 compacted summary"),
            ConversationItem::user(N15_PROMPT),
        ];
        let result = n15_plain_rewrite(&fixture, &on_disk, &compacted).await;
        assert!(result.is_err(), "the plain replace overwrote a compound authority: {result:?}");
        assert_eq!(
            n15_chat_bytes(&fixture),
            n15_jsonl(&on_disk),
            "the plain replace rewrote the chat file under a compound authority"
        );
    });
}

/// H1: a landed compound authority, its chat file, and a compaction to try over it.
async fn n15_h1_landed_compound() -> (NativeProjectionDiskFixture, Vec<ConversationItem>, Vec<ConversationItem>) {
    let (fixture, _) = n15_refused_fixture().await;
    n15_land_late(&fixture).await;
    let on_disk = n15_after_items(&fixture);
    let compacted = vec![
        ConversationItem::user("n15 h1 compacted summary"),
        ConversationItem::user(N15_PROMPT),
    ];
    (fixture, on_disk, compacted)
}

/// An authority file that cannot be read as a record is not trusted as plain. The refusal comes
/// from the lock acquisition's recovery check (it rejects the file before the guard runs), so the
/// guard's own `Err(_) => true` arm is a second line of defence.
#[test]
fn n15_h1_unparseable_authority_refuses_the_plain_replace() {
    n15_local(async {
        let (fixture, on_disk, compacted) = n15_h1_landed_compound().await;
        let record = n15_native_history_dir(fixture.directory.path()).join("authority.json");
        std::fs::write(&record, b"not json").unwrap();
        let result = n15_plain_rewrite(&fixture, &on_disk, &compacted).await;
        assert!(result.is_err(), "an unparseable authority was trusted as plain: {result:?}");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&on_disk), "the chat file was rewritten");
    });
}

/// H1 extension (formal, HANDOFF-formal-kpbud-joint.md@7528f15): authority.json is missing while
/// other native control files exist (a partial retire). The plain replace must not treat that as
/// a session with no native authority.
#[test]
fn n15_h1_missing_authority_with_native_control_files_refuses_the_plain_replace() {
    n15_local(async {
        let (fixture, on_disk, compacted) = n15_h1_landed_compound().await;
        let native = n15_native_history_dir(fixture.directory.path());
        let others: Vec<&str> = ["authority.required", "current.json", "backup.json"]
            .into_iter()
            .filter(|name| native.join(name).exists())
            .collect();
        assert!(!others.is_empty(), "setup: other native control files exist: {others:?}");
        std::fs::remove_file(native.join("authority.json")).unwrap();
        let result = n15_plain_rewrite(&fixture, &on_disk, &compacted).await;
        assert!(
            result.is_err(),
            "authority.json missing with {others:?} present was trusted as plain: {result:?}"
        );
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&on_disk), "the chat file was rewritten");
    });
}

/// The kp-bud "grow" shape (formal BudgetJoint, `grow`: the landed after image is larger than
/// memory). A landed projection is pending, memory is `before ++ prompt` and well under the
/// window, and the chat file is `after ++ filler ++ prompt` (c32: the disk has an item memory
/// lacks; `filler` precedes `prompt` so compaction retains `prompt` as `last_user_query` and
/// drops `filler`), so the reconcile re-derives a memory that is over the window
/// (`actor/mod.rs` `reconcile_moved_native_projection`, divergent branch). Returns the fixture
/// and the window (`window`, or one hundred tokens over the estimate memory has now).
async fn kp_bud_grow_fixture(window: Option<u64>) -> (NativeProjectionDiskFixture, u64) {
    let fixture = native_projection_disk_fixture_with_prefix(vec![ConversationItem::system(
        "kp-bud system",
    )])
    .await;
    assert!(n15_pending(&fixture).await, "setup: the refused projection is pending");
    n15_land_late(&fixture).await;
    let prompt = ConversationItem::user(KP_BUD_PROMPT);
    n15_append(&fixture, vec![prompt.clone()]).await;
    let small = fixture.session.actor.chat_state_handle.get_estimated_total_tokens().await;
    let mut disk = fixture.write.image_bytes.to_vec();
    disk.extend(n15_jsonl(&[ConversationItem::user(KP_BUD_FILLER.repeat(600))]));
    disk.extend(n15_jsonl(&[prompt]));
    std::fs::write(n15_chat_file(&fixture), &disk).unwrap();
    assert!(n15_pending(&fixture).await, "setup: the landed projection is still pending");
    let window = window.unwrap_or(small + 100);
    let actor = &fixture.session.actor;
    let mut config = actor.chat_state_handle.get_sampling_config().await.unwrap();
    config.context_window = std::num::NonZeroU64::new(window).unwrap();
    actor.chat_state_handle.update_sampling_config(config);
    let _ = actor.chat_state_handle.get_sampling_config().await;
    eprintln!("KP_BUD_GROW setup memory_estimate={small} window={window}");
    (fixture, window)
}

/// kp-bud Me (formal BudgetJoint mutant "Me": no gate after the registration). A Selected turn
/// starts under the window; the registration's reconcile re-derives a history that is over it.
/// The refuse-only gate right before the request is built (`turn.rs`, after the registration)
/// is the only thing between that history and an oversize sample: the turn is refused visibly
/// with `context_budget_exceeded` and nothing over the window goes out. The disk is slow once, so
/// the turn-start reconcile (D1) times out and does not grow memory first.
#[test]
fn kp_bud_registration_reconcile_that_grows_memory_refuses_the_over_window_sample() {
    n15_local(async {
        let (fixture, window) = kp_bud_grow_fixture(None).await;
        // The turn-start reconcile (D1) would grow memory before the top gate and take the
        // compaction path. A slow disk makes it time out, so that growth happens only at the
        // registration, after the top gate: the case the gate after the registration guards.
        fixture
            .session
            .stall_next_reconcile_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let turn = kp_bud_run(&fixture, window, true).await;
        assert_eq!(turn.over_window_samples(), 0, "the turn sampled the grown history over the window");
        assert_eq!(
            n15_error_field(&turn.outcome, "code"),
            "context_budget_exceeded",
            "the over-window turn was not refused visibly: {:?}",
            n15_error_field(&turn.outcome, "message")
        );
        assert!(!n15_pending(&fixture).await, "setup: the registration reconciled the landed projection");
    });
}

/// kp-bud D1 (formal HANDOFF-formal-kpbud-joint.md@7528f15): the same grown history, but the
/// window leaves room for a compacted history. The pre-sampling compaction and the top gate run
/// before the registration and see the small memory; only the registration's reconcile grows
/// it, and the refuse-only gate would then refuse a turn that one compaction fixes. The turn
/// reconciles a landed projection first (`reconcile_pending_projection_before_compaction`), so
/// the top gate sees the history the registration would adopt and compacts it once.
#[test]
fn kp_bud_turn_start_reconcile_lets_one_compaction_fix_a_grown_history() {
    n15_local(async {
        let (fixture, window) = kp_bud_grow_fixture(Some(1000)).await;
        let turn = kp_bud_run(&fixture, window, true).await;
        assert!(
            turn.outcome.is_ok(),
            "the turn was refused although one compaction fits: {:?}",
            n15_error_field(&turn.outcome, "message")
        );
        assert_eq!(turn.summaries(), 1, "the grown history was not compacted once");
        assert_eq!(turn.samples().len(), 1, "the turn did not sample once");
        assert_eq!(turn.over_window_samples(), 0, "the turn sampled the grown history");
        assert!(!n15_pending(&fixture).await, "the projection is still pending");
    });
}

// ---- kp-wedge: B_anchor on the real storage (formal, HANDOFF-formal-kpbud-joint.md@7528f15) ----

/// The refused fixture after its pending projection was cleared without landing (c30): the disk
/// holds the legacy head of the ordinary commit, memory a non-compound checkpoint.
async fn n15w_legacy_fixture() -> (NativeProjectionDiskFixture, Vec<u8>) {
    let (fixture, _) = n15_refused_fixture().await;
    n15_append(&fixture, vec![ConversationItem::user(N15_PROMPT)]).await;
    assert_eq!(n15_register(&fixture, "n15w-clear").await, Ok(()), "setup: the pending record cleared");
    assert!(!n15_pending(&fixture).await, "setup: nothing pending");
    let authority = std::fs::read(n15_native_history_dir(fixture.directory.path()).join("authority.json")).unwrap();
    let header: serde_json::Value = serde_json::from_slice(&authority).unwrap();
    assert!(header.get("record_kind").is_none(), "setup: a legacy head, got {header}");
    (fixture, authority)
}

/// The wedge on the real storage: a compaction on a non-compound checkpoint commits as the first
/// compound, a Rewrite anchored on the legacy head's digest; memory, the chat file and the disk
/// checkpoint agree, so the next Selected registration (which reads the checkpoint back from
/// disk as a reopen does) is not refused.
#[test]
fn n15w_legacy_head_compaction_commits_an_anchored_rewrite_and_registers() {
    n15_local(async {
        let (fixture, legacy) = n15w_legacy_fixture().await;
        let compacted = vec![
            ConversationItem::user("n15w compacted summary"),
            ConversationItem::user(N15_PROMPT),
        ];
        n15_compact(&fixture, compacted.clone()).await;
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&compacted), "setup: the compaction committed");
        assert_eq!(n15_jsonl(&n15_memory(&fixture).await), n15_jsonl(&compacted), "setup: memory took it");
        let authority = std::fs::read(n15_native_history_dir(fixture.directory.path()).join("authority.json")).unwrap();
        let commit: serde_json::Value = serde_json::from_slice(&authority).unwrap();
        assert_eq!(commit["record_kind"], "native_compound_commit", "the compaction did not commit a compound: {commit}");
        assert_eq!(commit["operation"], "rewrite", "the first compound is not a Rewrite: {commit}");
        assert_eq!(
            commit["previous_authority_digest"],
            xai_chat_state::persistence::native::digest(&legacy),
            "the first compound is not anchored on the legacy head"
        );
        assert_eq!(n15_register(&fixture, "n15w-after-compaction").await, Ok(()), "registration refused");
        n15_assert_no_defect();
    });
}

/// kp-wedge item 2 (formal, HANDOFF-formal-kpwedge-normalize.md, `SI_gonly_head_ok_env__NoWedge`):
/// a bootstrap timeout leaves memory without a checkpoint, so it routes the rewrite plain while
/// the disk holds a legacy head that describes the history being replaced. The storage's plain
/// guard refused only a compound authority, so R was written beside a head describing L and native
/// was unavailable at the next open. A plain rewrite that memory routed without a checkpoint
/// refuses under any authority.json.
#[test]
fn n15w_bootstrap_timeout_plain_replace_refuses_a_legacy_head() {
    n15_local(async {
        let (fixture, legacy) = n15w_legacy_fixture().await;
        let on_disk = n15_memory(&fixture).await;
        let compacted = vec![ConversationItem::user("n15w timeout compacted")];
        let chat_before = n15_chat_bytes(&fixture);
        let result = n15_plain_rewrite(&fixture, &on_disk, &compacted).await;
        assert!(result.is_err(), "a plain rewrite memory routed without a checkpoint was written beside a legacy head: {result:?}");
        assert_eq!(n15_chat_bytes(&fixture), chat_before, "the chat file was rewritten beside the legacy head");
        let authority = std::fs::read(n15_native_history_dir(fixture.directory.path()).join("authority.json")).unwrap();
        assert_eq!(authority, legacy, "the authority changed");
    });
}

/// kp-wedge (a): a partial retire that leaves only materialized.json behind is not a session with
/// no native authority; the plain replace refuses it (the marker is in the existence set).
#[test]
fn n15w_marker_only_partial_retire_refuses_the_plain_replace() {
    n15_local(async {
        let (fixture, on_disk, compacted) = n15_h1_landed_compound().await;
        let native = n15_native_history_dir(fixture.directory.path());
        if !native.join("materialized.json").exists() {
            std::fs::write(native.join("materialized.json"), b"{\"format_version\":1}").unwrap();
        }
        for name in ["authority.json", "authority.required", "current.json", "backup.json"] {
            let _ = std::fs::remove_file(native.join(name));
        }
        assert!(native.join("materialized.json").exists(), "setup: only the marker is left");
        let result = n15_plain_rewrite(&fixture, &on_disk, &compacted).await;
        assert!(result.is_err(), "a lone materialized.json was trusted as plain: {result:?}");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&on_disk), "the chat file was rewritten");
    });
}

/// kp-wedge (b): after a non-compound checkpoint's caller rewrote the history, the disk holds the
/// first compound anchored on the legacy head, memory and the chat file agree, and the next
/// Selected registration (which reads the checkpoint back from disk) is not refused.
async fn n15w_assert_anchored_after(fixture: &NativeProjectionDiskFixture, legacy: &[u8], what: &str) {
    fixture.fifo_flush().await;
    let authority = std::fs::read(n15_native_history_dir(fixture.directory.path()).join("authority.json")).unwrap();
    let commit: serde_json::Value = serde_json::from_slice(&authority).unwrap();
    assert_eq!(commit["record_kind"], "native_compound_commit", "{what} did not commit a compound: {commit}");
    assert_eq!(
        commit["previous_authority_digest"],
        xai_chat_state::persistence::native::digest(legacy),
        "{what} is not anchored on the legacy head"
    );
    assert_eq!(n15_chat_bytes(fixture), n15_jsonl(&n15_memory(fixture).await), "{what}: memory and the chat file differ");
    assert_eq!(n15_register(fixture, "n15w-after-caller").await, Ok(()), "registration refused after {what}");
    n15_assert_no_defect();
}

/// N1 (b): the system prompt publish of the /memory toggle (`memory_control.rs`) swaps the
/// system head. On a non-compound checkpoint it goes through the guarded settle.
#[test]
fn n15w_memory_toggle_prompt_publish_commits_an_anchored_rewrite_and_registers() {
    n15_local(async {
        let (fixture, legacy) = n15w_legacy_fixture().await;
        let before = n15_memory(&fixture).await;
        fixture.session.actor.publish_agent_prompt().await;
        assert_ne!(
            n15_jsonl(&n15_memory(&fixture).await),
            n15_jsonl(&before),
            "setup: the publish did not change the history"
        );
        n15w_assert_anchored_after(&fixture, &legacy, "the system prompt publish").await;
    });
}

/// N1 (b): `ensure_prefix_ready` runs on every prompt that follows a deferred prefix, and inserts
/// the user message prefix with a full replace. On a non-compound checkpoint it goes through the
/// guarded settle.
#[test]
fn n15w_ensure_prefix_ready_commits_an_anchored_rewrite_and_registers() {
    n15_local(async {
        let (fixture, legacy) = n15w_legacy_fixture().await;
        let before = n15_memory(&fixture).await;
        fixture
            .session
            .actor
            .deferred_prefix
            .arm(tokio::spawn(async { "n15w user message prefix".to_string() }), false);
        fixture.session.actor.ensure_prefix_ready().await;
        assert_ne!(
            n15_jsonl(&n15_memory(&fixture).await),
            n15_jsonl(&before),
            "setup: the prefix did not change the history"
        );
        n15w_assert_anchored_after(&fixture, &legacy, "ensure_prefix_ready").await;
    });
}

/// kp-wedge (c), formal's ruling (SpawnInstall.tla, lab@d72dc75): the spawn path's history
/// install is `replace_conversation_guarded(R)` only. Under a landed compound authority the
/// guarded plain replace refuses, so R is not installed and memory and the chat file stay as
/// they were: memory == disk (MemChatAgree). The old shape installed R in memory only and broke
/// it.
#[test]
fn n15w_spawn_install_keeps_memory_equal_to_disk_under_a_compound_authority() {
    n15_local(async {
        let (fixture, on_disk, _compacted) = n15_h1_landed_compound().await;
        let memory_before = n15_memory(&fixture).await;
        let mut reconciled = on_disk.clone();
        reconciled.push(ConversationItem::user("n15w spawn reconciled prefix"));
        crate::session::acp_session::spawn::install_spawned_conversation(
            &fixture.session.actor.chat_state_handle,
            reconciled.clone(),
        );
        let _ = n15_memory(&fixture).await;
        fixture.fifo_flush().await;
        let _ = n15_memory(&fixture).await;
        assert_eq!(
            n15_chat_bytes(&fixture),
            n15_jsonl(&on_disk),
            "the spawn install rewrote the chat file under a landed compound authority"
        );
        assert_eq!(
            n15_jsonl(&n15_memory(&fixture).await),
            n15_chat_bytes(&fixture),
            "memory and the chat file differ after the spawn install (memory before: {} items)",
            memory_before.len()
        );
    });
}

/// kp-bud N-me1: the provider reported more tokens than the history's own estimate (system and
/// tool overhead). The registration's reconcile re-derives a larger history. The estimate must
/// grow by what the history gained, keeping the overhead, or a history over the window by that
/// overhead passes the gate.
#[test]
fn kp_bud_reconcile_growth_keeps_the_provider_overhead_in_the_estimate() {
    n15_local(async {
        let (fixture, _) = kp_bud_grow_fixture(None).await;
        let h = &fixture.session.actor.chat_state_handle;
        let before_items = state_estimate(&n15_memory(&fixture).await);
        h.record_token_usage(before_items + 500);
        let before = h.get_estimated_total_tokens().await;
        let r = h.reconcile_native_history_projection().await;
        let after_items = state_estimate(&n15_memory(&fixture).await);
        let after = h.get_estimated_total_tokens().await;
        eprintln!("NME1 reconcile={r:?} before={before} after={after} items_before={before_items} items_after={after_items}");
        assert!(after_items > before_items, "setup: the reconcile did not grow the history");
        assert_eq!(
            after,
            before + (after_items - before_items),
            "the estimate lost the provider overhead across the reconcile"
        );
    });
}

fn state_estimate(items: &[ConversationItem]) -> u64 {
    xai_chat_state::estimate_conversation_tokens(items)
}

// ---- kp-wedge item 2 (formal ruling, lab 677c222; spec/AnchorRoute.tla): the plain guard under a
// legacy head is decided by the storage, from the disk, not by an actor flag. ----

/// AR_el_el_bf0_st0_nw0_ua1_ro0_cr0__safety (the cancel-ack window): memory holds a candidate
/// checkpoint that is not stale and not yet anchored (write_native_cancel, mutations.rs:1146-1155;
/// the repair settles before settle_native_cancel_ack anchors it), so it routes a plain rewrite
/// while believing it knows the checkpoint. The legacy head still describes the chat file, so
/// writing R beside it is a new wedge: the storage must refuse it, whatever memory believes.
#[test]
fn n15w_plain_rewrite_beside_a_head_that_still_describes_the_chat_is_refused() {
    n15_local(async {
        let (fixture, legacy) = n15w_legacy_fixture().await;
        let on_disk = n15_memory(&fixture).await;
        let compacted = vec![ConversationItem::user("n15w cancel-window compacted")];
        let chat_before = n15_chat_bytes(&fixture);
        // Memory's belief does not reach the storage (no flag); the disk decides.
        let result = n15_plain_rewrite(&fixture, &on_disk, &compacted).await;
        assert!(result.is_err(), "a plain rewrite was written beside a head that still describes the chat file: {result:?}");
        assert_eq!(n15_chat_bytes(&fixture), chat_before, "the chat file was rewritten beside the legacy head");
        let authority = std::fs::read(n15_native_history_dir(fixture.directory.path()).join("authority.json")).unwrap();
        assert_eq!(authority, legacy, "the authority changed");
    });
}

/// AR_el_el_bf0_st1_nw0_ua0_ro1_cr0__RewriteLandsUnlessIndet (a reopened stale head): an earlier
/// plain write already moved the chat file away from what the legacy head describes, so a reopen
/// reads StaleHistory and memory holds no checkpoint. The head no longer describes the chat file,
/// so a plain rewrite cannot wedge it and must land; refusing it refuses the session for good.
#[test]
fn n15w_plain_rewrite_beside_a_stale_legacy_head_lands_after_a_reopen() {
    n15_local(async {
        use crate::session::storage::StorageAdapter;
        let (fixture, legacy) = n15w_legacy_fixture().await;
        let stale = vec![ConversationItem::user("n15w unguarded plain write")];
        std::fs::write(n15_chat_file(&fixture), n15_jsonl(&stale)).unwrap();
        let info = fixture.session.actor.session_info.clone();
        let reopened = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        assert!(
            matches!(
                reopened.read_native_history(&info).await,
                Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::StaleHistory)
            ),
            "setup: the reopen reads a stale head"
        );
        let compacted = vec![ConversationItem::user("n15w compacted after the reopen")];
        let result = n15_plain_rewrite(&fixture, &stale, &compacted).await;
        assert_eq!(result, Ok(()), "a plain rewrite beside a stale legacy head was refused (refused for good)");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&compacted), "the chat file is not the rewrite");
        let authority = std::fs::read(n15_native_history_dir(fixture.directory.path()).join("authority.json")).unwrap();
        assert_eq!(authority, legacy, "the plain rewrite touched the authority");
    });
}

fn kp_disc_kinds(items: &[ConversationItem]) -> String {
    items
        .iter()
        .map(|item| match item {
            ConversationItem::Discovery { .. } => "disc",
            ConversationItem::System(_) => "sys",
            ConversationItem::User(_) => "user",
            ConversationItem::Assistant(_) => "asst",
            _ => "other",
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The native ledger and active dispositions on disk.
fn kp_disc_ledger(fixture: &NativeProjectionDiskFixture) -> (Value, Value) {
    let dir = fixture.directory.path();
    let record: Value =
        serde_json::from_slice(&std::fs::read(dir.join("native_history/current.json")).unwrap())
            .unwrap();
    (native_blob(dir, &record["ledger"]), native_blob(dir, &record["active"]))
}

fn kp_disc_roles(ledger: &Value) -> Vec<String> {
    ledger["accounting"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| format!("{}@{}", row["role"].as_str().unwrap_or("?"), row["view_item"]))
                .collect()
        })
        .unwrap_or_default()
}

/// kp-disc: a compaction of a
/// Selected native history drops its Discovery members. `prepare_rewrite` marks the dropped
/// accounting links SourceOnly, while the ledger groups and the active dispositions stay.
/// With the hybrid fix, the next Selected turn treats an all-SourceOnly Discovery group as not
/// Keep (Strip, no raw or neutral output) and is not refused `InvalidHistory`.
#[test]
fn kp_disc_selected_compaction_drops_discovery_then_next_selected_turn() {
    n15_local(async {
        let fixture = native_projection_disk_fixture_with_prefix(vec![ConversationItem::system(
            "kp-disc system",
        )])
        .await;
        n15_land_late(&fixture).await;
        let h = &fixture.session.actor.chat_state_handle;
        h.reconcile_native_history_projection().await.unwrap();
        assert!(!n15_pending(&fixture).await, "setup: the landed projection is reconciled");
        let before_kinds = kp_disc_kinds(&n15_memory(&fixture).await);
        assert_eq!(before_kinds.matches("disc").count(), 2, "setup: two Discovery members in memory: {before_kinds}");
        let (ledger_before, active_before) = kp_disc_ledger(&fixture);

        let actor = &fixture.session.actor;
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
        let compacted = actor
            .run_compact_only(
                super::compaction::AutoCompactTriggerInfo {
                    tokens_used: 10_000,
                    context_window: 1,
                    percentage: 100,
                    reason_override: None,
                },
                false,
            )
            .await;
        assert!(compacted.is_ok(), "setup: the compaction failed: {compacted:?}");
        let mem = n15_memory(&fixture).await;
        assert_eq!(kp_disc_kinds(&mem).matches("disc").count(), 0, "setup: the compaction kept Discovery members");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "setup: the chat file is not the compacted memory");
        let (ledger_after, active_after) = kp_disc_ledger(&fixture);
        assert!(
            kp_disc_roles(&ledger_after).iter().all(|role| role.starts_with("SourceOnly@null")),
            "the dropped links are not all SourceOnly: {:?}",
            kp_disc_roles(&ledger_after)
        );
        assert_eq!(ledger_after["groups"], ledger_before["groups"], "the ledger groups changed");
        assert_eq!(active_after["dispositions"], active_before["dispositions"], "the active dispositions changed");

        let first = kp_bud_run(&fixture, 1_000_000, true).await;
        eprintln!(
            "KP_DISC first next turn ok={} code={:?} requests={}",
            first.outcome.is_ok(),
            n15_error_field(&first.outcome, "code"),
            first.requests.len()
        );
        let turn = kp_bud_run(&fixture, 1_000_000, true).await;
        eprintln!(
            "KP_DISC second next turn ok={} code={:?} requests={}",
            turn.outcome.is_ok(),
            n15_error_field(&turn.outcome, "code"),
            turn.requests.len()
        );
        eprintln!(
            "KP_DISC next turn ok={} code={:?} message={:?} requests={}",
            turn.outcome.is_ok(),
            n15_error_field(&turn.outcome, "code"),
            n15_error_field(&turn.outcome, "message"),
            turn.requests.len()
        );
        assert_eq!(
            n15_error_field(&turn.outcome, "code"),
            "",
            "the next Selected turn after the compaction was refused: {}",
            n15_error_field(&turn.outcome, "message")
        );
        assert_eq!(turn.samples().len(), 1, "the next Selected turn did not sample once");
        let after = n15_memory(&fixture).await;
        assert!(
            mem.iter().all(|item| {
                let line = n15_jsonl(std::slice::from_ref(item));
                after.iter().any(|a| n15_jsonl(std::slice::from_ref(a)) == line)
            }),
            "the refused turn lost compacted items"
        );
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&after), "memory and the chat file disagree");
    });
}

/// kp-disc (formal hybrid, `PendingKept` in `CompactDiscovery.tla`): compaction drops Completed
/// Discovery members (whose links become `SourceOnly`), while never dropping a `LivePending`
/// Discovery group (`AwaitResults` / `ContinueOriginal`). Both `compaction.rs` (retains the
/// pending item) and `prepare_rewrite_from` (refuses any rewrite that drops a `LivePending`
/// member) uphold the invariant.
#[test]
fn kp_disc_compaction_keeps_live_pending_discovery_group() {
    n15_local(async {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let fixture = native_projection_disk_fixture_with_prefix(vec![ConversationItem::system(
            "kp-disc pending system",
        )])
        .await;
        n15_land_late(&fixture).await;
        let h = &fixture.session.actor.chat_state_handle;
        h.reconcile_native_history_projection().await.unwrap();
        assert!(!n15_pending(&fixture).await, "setup: the landed projection is reconciled");

        // Append a LivePending Messages server_tool_use (stop_reason = "tool_use", no result yet).
        let pending_raw = json!({
            "type": "server_tool_use",
            "id": "srvtoolu_kp_disc_pending",
            "name": "tool_search_tool_regex",
            "input": {"query": "pending"}
        });
        let pending_item = ConversationItem::Discovery {
            item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                pending_raw.clone(),
            )
            .unwrap(),
        };
        let pending_digest = xai_chat_state::persistence::native::history_boundary(
            std::slice::from_ref(&pending_item),
        )
        .unwrap()
        .digest;
        let lineage = h
            .read_native_history()
            .await
            .unwrap()
            .checkpoint
            .unwrap()
            .record
            .lineage
            .id
            .clone();
        let lease = h
            .begin_native_capture(lineage, "kp-disc-pending-req".into(), 1)
            .await
            .unwrap();
        let attempt = NativeAttemptEvidence {
            attempt: 1,
            admitted: true,
            response_started: true,
            provider_response_id: Some(json!("msg_kp_disc_pending")),
            source_stop_reason: Some("tool_use".into()),
            stream_complete: true,
            status: NativeResponseStatus::Accepted,
            blocks: vec![NativeCapturedBlock {
                wire_index: 0,
                arrival_ordinal: 0,
                raw: pending_raw.to_string(),
                partial_json: None,
                state: NativeBlockState::ClosedFaithful,
            }],
            usage: std::collections::BTreeMap::from([("input_tokens".into(), json!(10))]),
            messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
            latency_ms: Some(1),
            http_dispatches: 1,
            observed_bytes: 120,
            failed_block: None,
            view_roles: vec![Some((0, "Discovery".into()))],
            view_digests: vec![pending_digest.clone()],
        };
        h.append_native_evidence(
            "kp-disc-pending-req".into(),
            lease,
            NativeEvidenceEvent::Attempt(Arc::new(attempt)),
        )
        .await
        .unwrap();
        h.push_model_output(pending_item.clone());
        let with_pending = n15_memory(&fixture).await;
        fixture.fifo_flush().await;
        assert_eq!(
            kp_disc_kinds(&with_pending).matches("disc").count(),
            3,
            "setup: 2 Completed + 1 LivePending Discovery members"
        );
        let checkpoint = h.read_native_history().await.unwrap().checkpoint.unwrap();
        assert!(
            checkpoint.ledger.groups.iter().any(|g| g.state == "Completed")
                && checkpoint.ledger.groups.iter().any(|g| g.state == "LivePending"),
            "setup: checkpoint must hold both Completed and LivePending groups"
        );
        // Read the disk checkpoint (with its compound authority_digest) before compaction so we
        // can verify prepare_rewrite directly after the compaction check too.
        let disk_checkpoint = {
            use crate::session::storage::StorageAdapter;
            crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            )
            .read_native_history(&fixture.session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .unwrap()
        };

        // Real compaction: drops the 2 Completed Discovery members while keeping the LivePending one.
        let actor = &fixture.session.actor;
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
        let compacted = actor
            .run_compact_only(
                super::compaction::AutoCompactTriggerInfo {
                    tokens_used: 10_000,
                    context_window: 1,
                    percentage: 100,
                    reason_override: None,
                },
                false,
            )
            .await;
        assert!(compacted.is_ok(), "compaction with a LivePending group failed: {compacted:?}");
        let mem = n15_memory(&fixture).await;
        assert_eq!(
            kp_disc_kinds(&mem).matches("disc").count(),
            1,
            "compaction must drop Completed Discovery members and keep the LivePending one: {}",
            kp_disc_kinds(&mem)
        );
        assert!(
            mem.iter().any(|item| n15_jsonl(std::slice::from_ref(item))
                == n15_jsonl(std::slice::from_ref(&pending_item))),
            "the LivePending Discovery item was dropped from compacted memory"
        );
        assert!(
            kp_disc_kinds(&mem).starts_with("sys,user") && kp_disc_kinds(&mem).ends_with(",user,disc"),
            "the retained pending group must be last and after the summary: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(
            n15_chat_bytes(&fixture),
            n15_jsonl(&mem),
            "memory and chat file disagree after compaction with a LivePending group"
        );
        let (ledger_after, _) = kp_disc_ledger(&fixture);
        let roles = kp_disc_roles(&ledger_after);
        let groups = ledger_after["groups"].as_array().unwrap();
        let accounting = ledger_after["accounting"].as_array().unwrap();
        let completed_members = groups
            .iter()
            .find(|g| g["state"] == "Completed")
            .unwrap()["members"]
            .as_array()
            .unwrap();
        let pending_members = groups
            .iter()
            .find(|g| g["state"] == "LivePending")
            .unwrap()["members"]
            .as_array()
            .unwrap();
        assert_eq!(completed_members.len(), 2, "setup: Completed group has 2 members");
        assert_eq!(pending_members.len(), 1, "setup: LivePending group has 1 member");
        for member in completed_members {
            let row = accounting.iter().find(|r| &r["source"] == member).unwrap();
            assert_eq!(row["role"], "SourceOnly", "Completed member must be SourceOnly: {roles:?}");
            assert!(row["view_item"].is_null(), "Completed member must have null view_item: {roles:?}");
        }
        for member in pending_members {
            let row = accounting.iter().find(|r| &r["source"] == member).unwrap();
            assert_ne!(row["role"], "SourceOnly", "LivePending member became SourceOnly: {roles:?}");
            assert!(
                row["view_item"].as_u64().is_some(),
                "LivePending member lost its view_item: {roles:?}"
            );
        }

        // Storage-level invariant: prepare_rewrite accepts keeping the LivePending item and
        // refuses dropping it.
        let kept_pending = vec![
            ConversationItem::system("kp-disc pending system"),
            ConversationItem::user("summary with pending discovery"),
            pending_item.clone(),
        ];
        assert!(
            disk_checkpoint.prepare_rewrite(&with_pending, &kept_pending).is_ok(),
            "prepare_rewrite must allow dropping Completed groups when LivePending is kept"
        );
        let dropped_pending = vec![
            ConversationItem::system("kp-disc pending system"),
            ConversationItem::user("summary without pending discovery"),
        ];
        assert_eq!(
            disk_checkpoint.prepare_rewrite(&with_pending, &dropped_pending).err(),
            Some(NativeUnavailable::Incomplete),
            "prepare_rewrite must refuse dropping a LivePending Discovery group"
        );
    });
}

const KP_DISC_PAR_CALLS: [&str; 2] = ["toolu_kp_par_a", "toolu_kp_par_b"];

/// A LivePending Messages response with a Discovery `server_tool_use` and two parallel client
/// `tool_use` calls (both waiting in the ledger), pushed after a reconciled Selected history.
/// `delivered` of the two client results are pushed (in call order) before the caller compacts.
async fn kp_disc_parallel_pending_fixture(delivered: usize) -> NativeProjectionDiskFixture {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let fixture = native_projection_disk_fixture_with_prefix(vec![ConversationItem::system(
        "kp-disc parallel system",
    )])
    .await;
    n15_land_late(&fixture).await;
    let h = &fixture.session.actor.chat_state_handle;
    h.reconcile_native_history_projection().await.unwrap();
    assert!(!n15_pending(&fixture).await, "setup: the landed projection is reconciled");

    let discovery_raw = json!({
        "type": "server_tool_use",
        "id": "srvtoolu_kp_par",
        "name": "tool_search_tool_regex",
        "input": {"query": "parallel"}
    });
    let discovery_item = ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(discovery_raw.clone())
            .unwrap(),
    };
    let assistant_item = ConversationItem::assistant_tool_calls(
        KP_DISC_PAR_CALLS
            .iter()
            .map(|id| xai_grok_sampling_types::ToolCall {
                namespace: None,
                id: (*id).into(),
                name: "alpha__lookup".into(),
                arguments: "{}".into(),
            })
            .collect(),
    );
    let digest = |item: &ConversationItem| {
        xai_chat_state::persistence::native::history_boundary(std::slice::from_ref(item))
            .unwrap()
            .digest
    };
    let mut raws = vec![discovery_raw];
    raws.extend(KP_DISC_PAR_CALLS.iter().map(|id| {
        json!({"type": "tool_use", "id": id, "name": "alpha__lookup", "input": {}})
    }));
    let lineage = h
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap()
        .record
        .lineage
        .id
        .clone();
    let lease = h
        .begin_native_capture(lineage, "kp-disc-parallel-req".into(), 1)
        .await
        .unwrap();
    let attempt = NativeAttemptEvidence {
        attempt: 1,
        admitted: true,
        response_started: true,
        provider_response_id: Some(json!("msg_kp_disc_parallel")),
        source_stop_reason: Some("tool_use".into()),
        stream_complete: true,
        status: NativeResponseStatus::Accepted,
        blocks: raws
            .iter()
            .enumerate()
            .map(|(index, raw)| NativeCapturedBlock {
                wire_index: index as u32,
                arrival_ordinal: index as u64,
                raw: raw.to_string(),
                partial_json: None,
                state: NativeBlockState::ClosedFaithful,
            })
            .collect(),
        usage: std::collections::BTreeMap::from([("input_tokens".into(), json!(10))]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1),
        http_dispatches: 1,
        observed_bytes: 240,
        failed_block: None,
        view_roles: vec![
            Some((0, "Discovery".into())),
            Some((1, "Client".into())),
            Some((1, "Client".into())),
        ],
        view_digests: vec![digest(&discovery_item), digest(&assistant_item)],
    };
    let lease_end = lease.clone();
    h.append_native_evidence(
        "kp-disc-parallel-req".into(),
        lease,
        NativeEvidenceEvent::Attempt(Arc::new(attempt)),
    )
    .await
    .unwrap();
    // The sampler ends the lease when the response is done; a later capture reserves what is left.
    lease_end.finish();
    h.push_model_output(discovery_item);
    h.push_model_output(assistant_item);
    for id in KP_DISC_PAR_CALLS.iter().take(delivered) {
        h.push_tool_result(ConversationItem::tool_result(*id, format!("kp-disc result {id}")));
    }
    fixture.fifo_flush().await;
    let checkpoint = h.read_native_history().await.unwrap().checkpoint.unwrap();
    let waiting: Vec<_> = checkpoint
        .ledger
        .lifecycle
        .waiting_clients
        .iter()
        .filter(|client| client.delivery == "Waiting")
        .map(|client| client.client_id.as_str())
        .collect();
    assert_eq!(waiting, KP_DISC_PAR_CALLS, "setup: both parallel calls wait in the ledger");
    assert!(
        checkpoint.ledger.groups.iter().any(|g| g.state == "LivePending"),
        "setup: the Discovery group is LivePending"
    );
    fixture
}

async fn kp_disc_compact(fixture: &NativeProjectionDiskFixture) -> Vec<ConversationItem> {
    fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
    let compacted = fixture
        .session
        .actor
        .run_compact_only(
            super::compaction::AutoCompactTriggerInfo {
                tokens_used: 10_000,
                context_window: 1,
                percentage: 100,
                reason_override: None,
            },
            false,
        )
        .await;
    assert!(compacted.is_ok(), "setup: the compaction failed: {compacted:?}");
    let mem = n15_memory(fixture).await;
    assert_eq!(n15_chat_bytes(fixture), n15_jsonl(&mem), "memory and chat file disagree");
    mem
}

fn kp_disc_result_ids(items: &[ConversationItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.tool_call_id.to_string()),
            _ => None,
        })
        .collect()
}

/// Client `tool_use` ids and `tool_result` ids on a Messages request body, in wire order.
fn kp_disc_wire_pairs(body: &Value) -> (Vec<String>, Vec<String>) {
    let (mut calls, mut results) = (Vec::new(), Vec::new());
    for message in body["messages"].as_array().into_iter().flatten() {
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") => calls.push(block["id"].as_str().unwrap_or("").to_owned()),
                Some("tool_result") => {
                    results.push(block["tool_use_id"].as_str().unwrap_or("").to_owned())
                }
                _ => {}
            }
        }
    }
    (calls, results)
}

/// kp-disc review follow-up: a compaction between the delivery of the parallel client results
/// and the continuation request keeps the whole Assistant item, so it must also keep every
/// result of that item. After it, the next sample's wire pairs each client call with a result.
#[test]
fn kp_disc_compaction_keeps_every_result_of_a_parallel_pending_call_set() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(2).await;
        let mem = kp_disc_compact(&fixture).await;
        assert!(
            mem.iter().any(|item| matches!(item, ConversationItem::Assistant(a)
                if a.tool_calls.len() == 2)),
            "the pending Assistant item was dropped: {}",
            kp_disc_kinds(&mem)
        );
        let kinds = kp_disc_kinds(&mem);
        assert!(
            kinds.starts_with("sys,user") && kinds.ends_with(",user,disc,asst,other,other"),
            "the retained pending group must be last, contiguous and after the summary: {kinds}"
        );
        assert_eq!(
            kp_disc_result_ids(&mem),
            KP_DISC_PAR_CALLS,
            "compaction dropped a delivered result of the retained parallel call set: {}",
            kp_disc_kinds(&mem)
        );
        // The Selected send: the local tool search guard passes it because the fixture's calls
        // are registered tools (`alpha__lookup`) and the server search is live pending.
        let turn = kp_bud_run(&fixture, 1_000_000, true).await;
        assert!(!turn.samples().is_empty(), "the next turn did not sample: {:?}", n15_error_field(&turn.outcome, "message"));
        for body in turn.samples() {
            let (calls, results) = kp_disc_wire_pairs(body);
            assert_eq!(calls, KP_DISC_PAR_CALLS, "the wire lost a parallel call");
            assert_eq!(results, calls, "the wire leaves a parallel call unanswered");
        }
    });
}

/// The same set with only the first result delivered when the compaction runs: the delivered
/// sibling's result stays with the retained Assistant item, and the waiting call is the only
/// one left unanswered, as it was before the compaction.
#[test]
fn kp_disc_compaction_keeps_the_delivered_sibling_of_a_waiting_call() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        let mem = kp_disc_compact(&fixture).await;
        assert!(
            mem.iter().any(|item| matches!(item, ConversationItem::Assistant(a)
                if a.tool_calls.len() == 2)),
            "the pending Assistant item was dropped: {}",
            kp_disc_kinds(&mem)
        );
        let kinds = kp_disc_kinds(&mem);
        assert!(
            kinds.starts_with("sys,user") && kinds.ends_with(",user,disc,asst,other"),
            "the retained pending group must be last, contiguous and after the summary: {kinds}"
        );
        assert_eq!(
            kp_disc_result_ids(&mem),
            &KP_DISC_PAR_CALLS[..1],
            "compaction dropped the delivered sibling result: {}",
            kp_disc_kinds(&mem)
        );
    });
}

/// kp-disc follow-up (d): the ext `compact` command spawns `run_compact` while a turn task may
/// still be running its tool batch (`SessionCommand::CompactSession` has no turn-active check),
/// so a compaction can land between the first and the last result of a parallel call set. The
/// manual path keeps the pending group and the delivered result, the late result then appends
/// after the compacted history, and the next Selected send pairs every call with a result.
#[test]
fn kp_disc_manual_compact_while_a_parallel_tool_batch_runs_keeps_the_set_answerable() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
        let actor = &fixture.session.actor;
        actor
            .session_turn_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let compacted = super::switch_projection::HISTORY_S3_TEST_DOMAIN
            .scope(
                n15_domain(&fixture),
                super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                    xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
                    actor.run_compact(),
                ),
            )
            .await;
        assert!(compacted.is_ok(), "the manual compaction failed: {compacted:?}");
        let mem = n15_memory(&fixture).await;
        let kinds = kp_disc_kinds(&mem);
        assert!(
            kinds.starts_with("sys,user") && kinds.ends_with(",user,disc,asst,other"),
            "the manual compaction must keep the pending group and the delivered result, last: {kinds}"
        );
        assert_eq!(kp_disc_result_ids(&mem), &KP_DISC_PAR_CALLS[..1]);
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "memory and chat file disagree");

        let h = &fixture.session.actor.chat_state_handle;
        h.push_tool_result(ConversationItem::tool_result(
            KP_DISC_PAR_CALLS[1],
            format!("kp-disc result {}", KP_DISC_PAR_CALLS[1]),
        ));
        fixture.fifo_flush().await;
        let mem = n15_memory(&fixture).await;
        assert_eq!(kp_disc_result_ids(&mem), KP_DISC_PAR_CALLS, "the late result did not append");
        assert!(
            kp_disc_kinds(&mem).ends_with(",user,disc,asst,other,other"),
            "the late result must follow the retained group: {}",
            kp_disc_kinds(&mem)
        );
        let turn = kp_bud_run(&fixture, 1_000_000, true).await;
        assert!(
            !turn.samples().is_empty(),
            "the next Selected turn did not sample: {:?}",
            n15_error_field(&turn.outcome, "message")
        );
        for body in turn.samples() {
            let (calls, results) = kp_disc_wire_pairs(body);
            assert_eq!(calls, KP_DISC_PAR_CALLS, "the wire lost a parallel call");
            assert_eq!(results, calls, "the wire leaves a parallel call unanswered");
        }
    });
}

/// kp-compact-race: a result that is processed between the compaction's retention read and its
/// replace must survive. The hook pushes the second parallel result in that window; the replace
/// takes the whole conversation as its base, so a result that landed there is inside the base
/// and the compacted image has to carry it, or the next send has an unanswered call.
#[test]
fn kp_compact_race_result_between_retention_read_and_replace_survives() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        super::compaction::AFTER_RETENTION_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    handle.push_tool_result(ConversationItem::tool_result(
                        KP_DISC_PAR_CALLS[1],
                        format!("kp-disc result {}", KP_DISC_PAR_CALLS[1]),
                    ));
                })
            }));
        });
        let mem = kp_disc_compact(&fixture).await;
        assert_eq!(
            kp_disc_result_ids(&mem),
            KP_DISC_PAR_CALLS,
            "the result that landed after the retention read was dropped: {}",
            kp_disc_kinds(&mem)
        );
        let turn = kp_bud_run(&fixture, 1_000_000, true).await;
        assert!(
            !turn.samples().is_empty(),
            "the next Selected turn did not sample: {:?}",
            n15_error_field(&turn.outcome, "message")
        );
        for body in turn.samples() {
            let (calls, results) = kp_disc_wire_pairs(body);
            assert_eq!(calls, KP_DISC_PAR_CALLS, "the wire lost a parallel call");
            assert_eq!(results, calls, "the wire leaves a parallel call unanswered");
        }
    });
}

/// Flatten a wire body into `kind:id` tokens in order: `call:<id>`, `result:<id>`, `text`.
fn kp_race_wire_sequence(body: &Value) -> Vec<String> {
    let mut sequence = Vec::new();
    for message in body["messages"].as_array().into_iter().flatten() {
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") => {
                    sequence.push(format!("call:{}", block["id"].as_str().unwrap_or("")))
                }
                Some("tool_result") => sequence.push(format!(
                    "result:{}",
                    block["tool_use_id"].as_str().unwrap_or("")
                )),
                Some("text") => sequence.push("text".to_string()),
                Some(other) => sequence.push(other.to_string()),
                None => {}
            }
        }
    }
    sequence
}

/// (3) The carried result of the late sibling sits right after its call's group on the next
/// Selected send, not after the compaction summary.
#[test]
fn kp_compact_race_carried_result_sits_right_after_its_call_on_the_wire() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        super::compaction::AFTER_RETENTION_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    handle.push_tool_result(ConversationItem::tool_result(
                        KP_DISC_PAR_CALLS[1],
                        format!("kp-disc result {}", KP_DISC_PAR_CALLS[1]),
                    ));
                })
            }));
        });
        let mem = kp_disc_compact(&fixture).await;
        assert_eq!(kp_disc_result_ids(&mem), KP_DISC_PAR_CALLS, "{}", kp_disc_kinds(&mem));
        let turn = kp_bud_run(&fixture, 1_000_000, true).await;
        assert!(!turn.samples().is_empty(), "the next Selected turn did not sample");
        for body in turn.samples() {
            let sequence = kp_race_wire_sequence(body);
            let first_call = sequence
                .iter()
                .position(|token| token == &format!("call:{}", KP_DISC_PAR_CALLS[0]))
                .expect("the wire has the first parallel call");
            let group: Vec<String> = sequence[first_call..].iter().take(4).cloned().collect();
            assert_eq!(
                group,
                vec![
                    format!("call:{}", KP_DISC_PAR_CALLS[0]),
                    format!("call:{}", KP_DISC_PAR_CALLS[1]),
                    format!("result:{}", KP_DISC_PAR_CALLS[0]),
                    format!("result:{}", KP_DISC_PAR_CALLS[1]),
                ],
                "the carried result is not right after its call's group: {sequence:?}"
            );
        }
    });
}

/// (2) The hook shortens memory by one item (a guarded replace that installs) after the
/// retention read, so the snapshot is longer than memory. The first replace is refused, and the
/// retry (kp-compact-retry) compacts the shortened history: the removed item is not brought back.
/// A shell that passes `0` as the snapshot disables the stale-snapshot check, so it installs the
/// stale image, removed item included, and fails this test.
#[test]
fn kp_compact_race_memory_shortened_after_the_retention_read_retries_from_the_shorter_history() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        let shortened = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = shortened.clone();
        super::compaction::AFTER_RETENTION_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    let mut shorter = handle.get_conversation().await;
                    let removed = shorter.pop().unwrap();
                    assert!(
                        handle.replace_conversation_guarded_acked(shorter).await,
                        "setup: the shortening replace installed"
                    );
                    *record.lock().unwrap() = vec![removed];
                })
            }));
        });
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
        let compacted = fixture
            .session
            .actor
            .run_compact_only(
                super::compaction::AutoCompactTriggerInfo {
                    tokens_used: 10_000,
                    context_window: 1,
                    percentage: 100,
                    reason_override: None,
                },
                false,
            )
            .await;
        fixture.fifo_flush().await;
        assert!(compacted.is_ok(), "the compaction did not retry over the shortened history: {compacted:?}");
        let mem = n15_memory(&fixture).await;
        let removed = serde_json::to_string(&shortened.lock().unwrap()[0]).unwrap();
        assert!(
            !mem.iter().any(|item| serde_json::to_string(item).unwrap() == removed),
            "the item the shortening removed came back: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "memory and chat file disagree");
    });
}

/// kp-compact-window: the turn starts a new tool call in the window between the retention read and
/// the replace, and its result lands there too, next to the second result of the retained
/// parallel set. All of it must survive the compaction, and a later result for a second new call
/// must find its call instead of becoming an orphan on the next Selected send.
#[test]
fn kp_compact_window_new_tool_call_in_the_window_survives_and_its_later_result_pairs() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        let new_call = |id: &str| xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: id.into(),
            name: "alpha__lookup".into(),
            arguments: "{}".into(),
        };
        let window = handle.clone();
        super::compaction::AFTER_RETENTION_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    window.push_assistant_response(ConversationItem::assistant_tool_calls(vec![
                        new_call("toolu_kp_win_a"),
                        new_call("toolu_kp_win_b"),
                    ]));
                    window.push_tool_result(ConversationItem::tool_result("toolu_kp_win_a", "kp-win result a"));
                    window.push_tool_result(ConversationItem::tool_result(
                        KP_DISC_PAR_CALLS[1],
                        format!("kp-disc result {}", KP_DISC_PAR_CALLS[1]),
                    ));
                })
            }));
        });
        let mem = kp_disc_compact(&fixture).await;
        assert_eq!(
            kp_disc_result_ids(&mem),
            [KP_DISC_PAR_CALLS[0], KP_DISC_PAR_CALLS[1], "toolu_kp_win_a"],
            "the window's call or result was dropped: {}",
            kp_disc_kinds(&mem)
        );
        handle.push_tool_result(ConversationItem::tool_result("toolu_kp_win_b", "kp-win result b"));
        fixture.fifo_flush().await;
        // An Inactive send: the window's call is a plain assistant item pushed outside the native
        // capture, which a Selected send refuses with or without a compaction (the new call of a
        // real native turn goes through the capture). The pairing is what this test checks.
        let turn = kp_bud_run(&fixture, 1_000_000, false).await;
        assert!(
            !turn.samples().is_empty(),
            "the next turn did not sample: {:?}",
            n15_error_field(&turn.outcome, "message")
        );
        for body in turn.samples() {
            let (calls, results) = kp_disc_wire_pairs(body);
            assert_eq!(
                calls,
                [KP_DISC_PAR_CALLS[0], KP_DISC_PAR_CALLS[1], "toolu_kp_win_a", "toolu_kp_win_b"],
                "the wire lost a call"
            );
            let mut sorted_calls = calls.clone();
            let mut sorted_results = results.clone();
            sorted_calls.sort();
            sorted_results.sort();
            assert_eq!(sorted_results, sorted_calls, "a call is unanswered or a result is an orphan on the wire");
        }
    });
}

/// kp-compact-summary: the turn starts a new tool call while the summary is being built, after
/// the history read the summary comes from and before the retention read. The call, its result and
/// the second result of the retained parallel set all land there. The window starts at the history
/// read, so every one of them survives, in order after the summary.
#[test]
fn kp_compact_summary_window_new_tool_call_during_the_summary_survives() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        let new_call = |id: &str| xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: id.into(),
            name: "alpha__lookup".into(),
            arguments: "{}".into(),
        };
        super::compaction::AFTER_HISTORY_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![
                        new_call("toolu_kp_sum_a"),
                        new_call("toolu_kp_sum_b"),
                    ]));
                    handle.push_tool_result(ConversationItem::tool_result("toolu_kp_sum_a", "kp-sum result a"));
                    handle.push_tool_result(ConversationItem::tool_result(
                        KP_DISC_PAR_CALLS[1],
                        format!("kp-disc result {}", KP_DISC_PAR_CALLS[1]),
                    ));
                })
            }));
        });
        let mem = kp_disc_compact(&fixture).await;
        assert_eq!(
            kp_disc_result_ids(&mem),
            [KP_DISC_PAR_CALLS[0], KP_DISC_PAR_CALLS[1], "toolu_kp_sum_a"],
            "the call or result that landed during the summary was dropped: {}",
            kp_disc_kinds(&mem)
        );
        let calls: Vec<String> = mem
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Assistant(assistant) => Some(assistant.tool_calls.iter().map(|c| c.id.to_string())),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(
            calls.contains(&"toolu_kp_sum_a".to_string()) && calls.contains(&"toolu_kp_sum_b".to_string()),
            "the new call was dropped: {calls:?}"
        );
    });
}

/// kp-compact-summary: a note lands while the summary is built, with nothing else in the window.
#[test]
fn kp_compact_summary_window_assistant_note_during_the_summary_survives() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(2).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        super::compaction::AFTER_HISTORY_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    handle.push_assistant_response(ConversationItem::assistant("kp-sum note during the summary"));
                })
            }));
        });
        let mem = kp_disc_compact(&fixture).await;
        let text = String::from_utf8(n15_jsonl(&mem)).unwrap();
        assert!(
            text.contains("kp-sum note during the summary"),
            "the note that landed during the summary was dropped: {}",
            kp_disc_kinds(&mem)
        );
    });
}

/// kp-compact-summary, control for the shell tests above: an assistant item pushed outside the
/// native capture makes a Selected send refuse (`native compound projection refused: Incomplete`)
/// with no compaction at all, while the same fixture without it samples. So the window tests end
/// on an Inactive send, and the refusal is not a compaction effect.
#[test]
fn kp_compact_control_assistant_outside_the_capture_refuses_a_selected_send_without_compaction() {
    n15_local(async {
        let clean = kp_disc_parallel_pending_fixture(2).await;
        let turn = kp_bud_run(&clean, 1_000_000, true).await;
        assert!(
            !turn.samples().is_empty(),
            "setup: the clean fixture must sample on a Selected send: {:?}",
            n15_error_field(&turn.outcome, "message")
        );
        let touched = kp_disc_parallel_pending_fixture(2).await;
        touched
            .session
            .actor
            .chat_state_handle
            .push_assistant_response(ConversationItem::assistant("kp-control outside the capture"));
        touched.fifo_flush().await;
        let turn = kp_bud_run(&touched, 1_000_000, true).await;
        assert!(turn.samples().is_empty(), "the Selected send sampled with an item outside the capture");
        assert_eq!(
            n15_error_field(&turn.outcome, "message"),
            "native compound projection refused: Incomplete"
        );
    });
}

/// A second natively captured response (a Discovery `server_tool_use` plus one client call) through
/// the chat-state handle, the way a turn captures one, so the window of a compaction can hold a live
/// pending group of its own.
async fn kp_win_capture_pending_group(
    handle: &xai_chat_state::ChatStateHandle,
    request: &str,
    discovery_id: &str,
    call_id: &str,
) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let discovery_raw = json!({
        "type": "server_tool_use",
        "id": discovery_id,
        "name": "tool_search_tool_regex",
        "input": {"query": "window"}
    });
    let discovery_item = ConversationItem::Discovery {
        item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(discovery_raw.clone()).unwrap(),
    };
    let assistant_item = ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
        namespace: None,
        id: call_id.into(),
        name: "alpha__lookup".into(),
        arguments: "{}".into(),
    }]);
    let digest = |item: &ConversationItem| {
        xai_chat_state::persistence::native::history_boundary(std::slice::from_ref(item)).unwrap().digest
    };
    let raws = vec![discovery_raw, json!({"type": "tool_use", "id": call_id, "name": "alpha__lookup", "input": {}})];
    let lineage = handle.read_native_history().await.unwrap().checkpoint.unwrap().record.lineage.id.clone();
    let lease = handle.begin_native_capture(lineage, request.into(), 2).await.unwrap();
    let attempt = NativeAttemptEvidence {
        attempt: 1,
        admitted: true,
        response_started: true,
        provider_response_id: Some(json!(format!("msg_{request}"))),
        source_stop_reason: Some("tool_use".into()),
        stream_complete: true,
        status: NativeResponseStatus::Accepted,
        blocks: raws
            .iter()
            .enumerate()
            .map(|(index, raw)| NativeCapturedBlock {
                wire_index: index as u32,
                arrival_ordinal: index as u64,
                raw: raw.to_string(),
                partial_json: None,
                state: NativeBlockState::ClosedFaithful,
            })
            .collect(),
        usage: std::collections::BTreeMap::from([("input_tokens".into(), json!(10))]),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1),
        http_dispatches: 1,
        observed_bytes: 240,
        failed_block: None,
        view_roles: vec![Some((0, "Discovery".into())), Some((1, "Client".into()))],
        view_digests: vec![digest(&discovery_item), digest(&assistant_item)],
    };
    let lease_end = lease.clone();
    handle
        .append_native_evidence(request.into(), lease, NativeEvidenceEvent::Attempt(Arc::new(attempt)))
        .await
        .unwrap();
    lease_end.finish();
    handle.push_model_output(discovery_item);
    handle.push_model_output(assistant_item);
}

fn kp_win_occurrences(items: &[ConversationItem], needle: &str) -> usize {
    items.iter().filter(|item| serde_json::to_string(item).unwrap().contains(needle)).count()
}

/// kp-compact-summary review: a prompt and an agent message land during the summary call. The image
/// rebuilds the last user query and the agent-message anchor from the conversation, and the replace
/// also carries the window raw, so reading the state context from a second read puts both in twice.
/// One source: the state context comes from the read the summary comes from.
#[test]
fn kp_compact_summary_prompt_and_agent_message_during_the_summary_appear_once() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(2).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        super::compaction::AFTER_HISTORY_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    handle.push_user_message(ConversationItem::agent_message("kp-dup subagent finished"));
                    handle.push_user_message(ConversationItem::user("<user_query>\nkp-dup new prompt\n</user_query>"));
                })
            }));
        });
        let mem = kp_disc_compact(&fixture).await;
        assert_eq!(
            (kp_win_occurrences(&mem, "kp-dup new prompt"), kp_win_occurrences(&mem, "kp-dup subagent finished")),
            (1, 1),
            "the prompt or the agent message is in the image twice: {}",
            kp_disc_kinds(&mem)
        );
    });
}

/// kp-compact-retry: a new prompt lands during the summary call and its synthetic cancel insert
/// answers the open call inside the summarised prefix, so the prefix digest no longer matches and
/// the first replace is refused. The compaction retries once from a fresh history read (which holds
/// the insert and the prompt), and that one installs: the steer and the synthetic result are each
/// in memory once, and the chat file agrees.
#[test]
fn kp_compact_retry_cancel_insert_in_the_prefix_retries_once_and_installs() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        // The unanswered call (par_b) is not the last item: the repair inserts its result inside
        // the prefix, not at its end.
        handle.push_assistant_response(ConversationItem::assistant("kp-pref note after the open call"));
        let reads = kp_retry_arm_history_hook(
            1,
            std::rc::Rc::new(move |round: usize| {
                let handle = handle.clone();
                Box::pin(async move {
                    if round == 0 {
                        handle.push_user_message(ConversationItem::user("<user_query>\nkp-pref steer\n</user_query>"));
                    }
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>
            }),
        );
        let compacted = kp_retry_compact(&fixture, 2).await;
        let mem = n15_memory(&fixture).await;
        assert!(compacted.is_ok(), "the compaction did not retry over the changed prefix: {compacted:?}; {}", kp_disc_kinds(&mem));
        assert_eq!(reads.get(), 2, "the compaction did not take a fresh history read for its retry");
        assert_eq!(kp_win_occurrences(&mem, "kp-pref steer"), 1, "the steer is missing or twice: {}", kp_disc_kinds(&mem));
        assert_eq!(
            kp_disc_result_ids(&mem).iter().filter(|id| id.as_str() == "toolu_kp_par_b").count(),
            1,
            "the open call's synthetic result is missing or twice: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "memory and chat file disagree");
    });
}

/// Arm `AFTER_HISTORY_READ` for `rounds + 1` history reads: each read counts, and the first
/// `rounds + 1` reads run `body(round)`. Returns the read counter.
fn kp_retry_arm_history_hook(
    rounds: usize,
    body: std::rc::Rc<dyn Fn(usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>,
) -> std::rc::Rc<std::cell::Cell<usize>> {
    let reads = std::rc::Rc::new(std::cell::Cell::new(0usize));
    fn arm(
        round: usize,
        rounds: usize,
        reads: std::rc::Rc<std::cell::Cell<usize>>,
        body: std::rc::Rc<dyn Fn(usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>,
    ) {
        super::compaction::AFTER_HISTORY_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                reads.set(reads.get() + 1);
                if round < rounds {
                    arm(round + 1, rounds, reads.clone(), body.clone());
                }
                body(round)
            }));
        });
    }
    arm(0, rounds, reads.clone(), body);
    reads
}

/// The ext `compact` entry (`SessionCommand::CompactSession` runs `run_compact`), with `summaries`
/// scripted summary responses.
async fn kp_retry_compact(fixture: &NativeProjectionDiskFixture, summaries: usize) -> Result<(), agent_client_protocol::Error> {
    for _ in 0..summaries {
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
    }
    let compacted = fixture.session.actor.run_compact().await;
    fixture.fifo_flush().await;
    compacted
}

/// `turns` real prompt turns, each with a tool call and its result, so the retained prune has
/// results old enough to hard-clear once the next real prompt lands.
async fn kp_retry_long_session(handle: &xai_chat_state::ChatStateHandle, turns: usize) {
    for turn in 0..turns {
        handle.increment_prompt_index();
        handle.push_user_message(ConversationItem::user(format!("<user_query>\nkp-retry prompt {turn}\n</user_query>")));
        let id = format!("toolu_kp_retry_{turn}");
        handle.push_assistant_response(ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
            namespace: None,
            id: id.clone().into(),
            name: "alpha__lookup".into(),
            arguments: "{}".into(),
        }]));
        handle.push_tool_result(ConversationItem::tool_result(&id, format!("kp-retry result {turn}")));
        handle.push_assistant_response(ConversationItem::assistant(format!("kp-retry done {turn}")));
    }
}

fn kp_retry_cleared(items: &[ConversationItem]) -> usize {
    items
        .iter()
        .filter(|item| matches!(item, ConversationItem::ToolResult(r) if r.content.contains("too old]")))
        .count()
}

/// kp-compact-retry: only the ext `compact` can run while a real prompt is pushed. In a session past
/// the hard-clear age (10 prompts), the prompt's end-of-push retained prune hard-clears an aged-out
/// result inside the summarised prefix, in place, so the prefix digest no longer matches and the
/// replace is refused. The compaction retries once from a fresh read and installs; the prompt is
/// in memory once.
#[test]
fn kp_compact_retry_ext_compact_overlapping_a_real_prompt_in_a_long_session_installs() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(2).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        kp_retry_long_session(&handle, 12).await;
        let cleared_before = kp_retry_cleared(&handle.get_conversation().await);
        let cleared_in_hook = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let seen = cleared_in_hook.clone();
        let hook_handle = handle.clone();
        let reads = kp_retry_arm_history_hook(
            1,
            std::rc::Rc::new(move |round: usize| {
                let handle = hook_handle.clone();
                let seen = seen.clone();
                Box::pin(async move {
                    if round == 0 {
                        handle.increment_prompt_index();
                        handle.push_user_message(ConversationItem::user("<user_query>\nkp-retry prompt during the compaction\n</user_query>"));
                        seen.set(kp_retry_cleared(&handle.get_conversation().await));
                    }
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>
            }),
        );
        let compacted = kp_retry_compact(&fixture, 2).await;
        assert!(
            cleared_in_hook.get() > cleared_before,
            "setup: the prompt's retained prune hard-cleared a prefix result ({cleared_before} -> {})",
            cleared_in_hook.get()
        );
        let mem = n15_memory(&fixture).await;
        assert!(compacted.is_ok(), "the ext compact overlapping a real prompt was refused: {compacted:?}");
        assert_eq!(reads.get(), 2, "the compaction did not take a fresh history read for its retry");
        assert_eq!(
            kp_win_occurrences(&mem, "kp-retry prompt during the compaction"),
            1,
            "the prompt is missing or twice: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "memory and chat file disagree");
    });
}

/// kp-compact-retry: the prefix changes again during the retry's summary call. The compaction is
/// refused after the one retry, visibly (`compaction_prefix_changed`), and memory is as the second
/// change left it.
#[test]
fn kp_compact_retry_prefix_changed_on_both_attempts_is_refused_visibly() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(2).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        kp_retry_long_session(&handle, 12).await;
        let after_hook = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let record = after_hook.clone();
        let hook_handle = handle.clone();
        let reads = kp_retry_arm_history_hook(
            1,
            std::rc::Rc::new(move |round: usize| {
                let handle = hook_handle.clone();
                let record = record.clone();
                Box::pin(async move {
                    handle.increment_prompt_index();
                    handle.push_user_message(ConversationItem::user(format!("<user_query>\nkp-retry overlap {round}\n</user_query>")));
                    *record.borrow_mut() = handle.get_conversation().await;
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>
            }),
        );
        let compacted = kp_retry_compact(&fixture, 2).await;
        let mem = n15_memory(&fixture).await;
        let error = format!("{:?}", compacted.as_ref().err());
        assert_eq!(reads.get(), 2, "the compaction did not retry exactly once");
        assert!(
            compacted.is_err() && error.contains("compaction_prefix_changed"),
            "a compaction whose prefix changed twice was not refused visibly: {error}"
        );
        assert_eq!(n15_jsonl(&mem), n15_jsonl(&after_hook.borrow()), "memory changed after the refused compaction");
        fixture.fifo_flush().await;
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "memory and chat file disagree after the refusal");
    });
}

/// kp-compact-summary review: a natively captured response lands during the summary call. Its
/// Discovery item and call are a live pending group past `history_len`, so the retention read must
/// leave them to the window: the group appears once, the checkpoint matches memory, and a later
/// result for its call pairs on an Inactive send. A retention read that ignores `before` retains
/// the group and the replace carries it again.
#[test]
fn kp_compact_summary_native_response_captured_during_the_summary_appears_once() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(2).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        super::compaction::AFTER_HISTORY_READ.with(|slot| {
            let handle = handle.clone();
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    kp_win_capture_pending_group(&handle, "kp-win-capture-req", "srvtoolu_kp_win", "toolu_kp_win_cap").await;
                })
            }));
        });
        let mem = kp_disc_compact(&fixture).await;
        assert_eq!(
            kp_win_occurrences(&mem, "srvtoolu_kp_win"),
            1,
            "the captured Discovery item is missing or in the image twice: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(
            kp_win_occurrences(&mem, "toolu_kp_win_cap"),
            1,
            "the captured call is missing or in the image twice: {}",
            kp_disc_kinds(&mem)
        );
        let checkpoint = handle.read_native_history().await.unwrap().checkpoint.unwrap();
        assert_eq!(checkpoint.matches_history(&mem), Ok(()), "the checkpoint no longer describes memory");
        handle.push_tool_result(ConversationItem::tool_result("toolu_kp_win_cap", "kp-win captured result"));
        fixture.fifo_flush().await;
        let turn = kp_bud_run(&fixture, 1_000_000, false).await;
        assert!(
            !turn.samples().is_empty(),
            "the next turn did not sample: {:?}",
            n15_error_field(&turn.outcome, "message")
        );
        for body in turn.samples() {
            let (calls, results) = kp_disc_wire_pairs(body);
            let mut sorted_calls = calls.clone();
            let mut sorted_results = results.clone();
            sorted_calls.sort();
            sorted_results.sort();
            assert_eq!(sorted_results, sorted_calls, "a call is unanswered or a result is an orphan on the wire");
            assert!(calls.contains(&"toolu_kp_win_cap".to_string()), "the wire lost the captured call");
        }
    });
}

/// Items other than the Codex remote compaction item, whose cross-provider fallback quotes the
/// history as text.
fn kp_retry_occurrences_outside_the_compaction_item(items: &[ConversationItem], needle: &str) -> usize {
    items
        .iter()
        .filter(|item| !matches!(item, ConversationItem::BackendToolCall(_)))
        .filter(|item| serde_json::to_string(item).unwrap().contains(needle))
        .count()
}

/// kp-compact-retry: the Codex remote v2 install on a session with a native checkpoint. A natively
/// captured response lands during the remote compaction call, so a live pending Discovery group
/// sits past the history read. The retention read must leave it to the window: the group appears
/// once and the checkpoint matches memory. A v2 retention read with no bound retains it and the
/// replace carries it again.
#[test]
fn kp_compact_retry_remote_v2_native_response_captured_during_the_compaction_appears_once() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(2).await;
        let actor = &fixture.session.actor;
        let handle = actor.chat_state_handle.clone();
        {
            let mut slot = actor.agent.borrow_mut();
            let agent = &*slot;
            let mut policy = agent.compaction_policy().clone();
            policy.two_pass_enabled = false;
            policy.remote_compaction_v2 = true;
            policy.memory_flush_enabled = false;
            policy.wall_clock_budget_secs = 30;
            *slot = xai_grok_agent::Agent::new(
                agent.definition().clone(),
                agent.prompt_context().clone(),
                agent.system_prompt().to_string(),
                agent.tool_bridge().clone(),
                agent.reminder_policy().clone(),
                policy,
                Vec::new(),
                true,
            );
        }
        let mut binding = handle.capture_transport_binding().await.unwrap();
        binding.config.api_backend = xai_grok_sampling_types::ApiBackend::Responses;
        binding.config.max_completion_tokens = Some(24_000);
        handle.install_transport_binding(binding).await.unwrap();
        let mut entry = crate::session::acp_session::support::entry_with_search_flag("u5a", true);
        entry.info.model_family = Some("codex".into());
        actor.models_manager.insert_test_entry("u5a", entry);
        let hook_handle = handle.clone();
        super::compaction::AFTER_HISTORY_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                Box::pin(async move {
                    kp_win_capture_pending_group(&hook_handle, "kp-v2-capture-req", "srvtoolu_kp_v2win", "toolu_kp_v2win_cap").await;
                })
            }));
        });
        let events = [
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","encrypted_content":"kp-v2-native-opaque-compaction"}}),
            json!({"type":"response.completed","response":{"id":"resp_kp_v2_native","usage":{"input_tokens":10,"output_tokens":5}}}),
        ];
        // The first summary was sampled before the captured response
        // advanced the head. Only the retry can publish a checkpoint.
        for _ in 0..2 {
            fixture.server.enqueue_response(
                "/v1/responses",
                ScriptedResponse::sse(events.iter().map(|e| SseEvent::data(e.to_string())).collect()),
            );
        }
        let compacted = actor.run_compact().await;
        fixture.fifo_flush().await;
        assert!(compacted.is_ok(), "the remote v2 compaction failed: {compacted:?}");
        assert_eq!(fixture.server.requests().iter().filter(|req| req.path == "/v1/responses").count(), 2);
        let mem = n15_memory(&fixture).await;
        assert!(
            serde_json::to_string(&mem).unwrap().contains("kp-v2-native-opaque-compaction"),
            "setup: the compaction took the remote v2 path: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(
            kp_retry_occurrences_outside_the_compaction_item(&mem, "srvtoolu_kp_v2win"),
            1,
            "the captured Discovery item is missing or twice: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(
            kp_retry_occurrences_outside_the_compaction_item(&mem, "toolu_kp_v2win_cap"),
            1,
            "the captured call is missing or twice: {}",
            kp_disc_kinds(&mem)
        );
        let checkpoint = handle.read_native_history().await.unwrap().checkpoint.unwrap();
        assert_eq!(checkpoint.matches_history(&mem), Ok(()), "the checkpoint no longer describes memory");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "memory and chat file disagree");
    });
}

/// Puts an `n15` fixture's session on the Codex remote compaction v2 path (Responses backend, codex
/// model family, `remote_compaction_v2`) and scripts `calls` remote compaction responses.
async fn kp_retry_v2_session(fixture: &NativeProjectionDiskFixture, calls: usize) {
    let actor = &fixture.session.actor;
    let handle = actor.chat_state_handle.clone();
    {
        let mut slot = actor.agent.borrow_mut();
        let agent = &*slot;
        let mut policy = agent.compaction_policy().clone();
        policy.two_pass_enabled = false;
        policy.remote_compaction_v2 = true;
        policy.memory_flush_enabled = false;
        policy.wall_clock_budget_secs = 30;
        *slot = xai_grok_agent::Agent::new(
            agent.definition().clone(),
            agent.prompt_context().clone(),
            agent.system_prompt().to_string(),
            agent.tool_bridge().clone(),
            agent.reminder_policy().clone(),
            policy,
            Vec::new(),
            true,
        );
    }
    let mut binding = handle.capture_transport_binding().await.unwrap();
    binding.config.api_backend = xai_grok_sampling_types::ApiBackend::Responses;
    binding.config.max_completion_tokens = Some(24_000);
    handle.install_transport_binding(binding).await.unwrap();
    let mut entry = crate::session::acp_session::support::entry_with_search_flag("u5a", true);
    entry.info.model_family = Some("codex".into());
    actor.models_manager.insert_test_entry("u5a", entry);
    for call in 0..calls {
        let events = [
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","encrypted_content":format!("kp-v2-remote-opaque-{call}")}}),
            json!({"type":"response.completed","response":{"id":format!("resp_kp_v2_remote_{call}"),"usage":{"input_tokens":10,"output_tokens":5}}}),
        ];
        fixture.server.enqueue_response(
            "/v1/responses",
            ScriptedResponse::sse(events.into_iter().map(|e| SseEvent::data(e.to_string())).collect()),
        );
    }
}

/// The ext `compact`, flushed to disk afterwards.
async fn kp_retry_v2_compact(fixture: &NativeProjectionDiskFixture) -> Result<(), agent_client_protocol::Error> {
    let compacted = fixture.session.actor.run_compact().await;
    fixture.fifo_flush().await;
    compacted
}

/// kp-compact-retry BLOCK (harness-lead review 6274140889, B1): on the Codex remote v2 path, the
/// prefix changes during the remote call itself. The long-window check after the remote call
/// (`codex_remote_compaction_v2_interjections`) sees the hard-cleared prefix and must refuse with
/// `compaction_prefix_changed`, so the retry runs; before, it returned a plain internal error and
/// the compaction was refused with no retry. Hard-clear trigger: a real prompt lands in a session
/// past the hard-clear age.
#[test]
fn kp_compact_retry_remote_v2_hard_clear_during_the_remote_call_retries_and_installs() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(2).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        kp_retry_v2_session(&fixture, 2).await;
        kp_retry_long_session(&handle, 12).await;
        let cleared_before = kp_retry_cleared(&handle.get_conversation().await);
        let cleared_in_hook = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let seen = cleared_in_hook.clone();
        let hook_handle = handle.clone();
        let reads = kp_retry_arm_history_hook(
            1,
            std::rc::Rc::new(move |round: usize| {
                let handle = hook_handle.clone();
                let seen = seen.clone();
                Box::pin(async move {
                    if round == 0 {
                        handle.increment_prompt_index();
                        handle.push_user_message(ConversationItem::user("<user_query>\nkp-retry v2 prompt during the remote call\n</user_query>"));
                        seen.set(kp_retry_cleared(&handle.get_conversation().await));
                    }
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>
            }),
        );
        let compacted = kp_retry_v2_compact(&fixture).await;
        assert!(
            cleared_in_hook.get() > cleared_before,
            "setup: the prompt's retained prune hard-cleared a prefix result ({cleared_before} -> {})",
            cleared_in_hook.get()
        );
        let remote_calls = fixture.server.requests().iter().filter(|r| r.path == "/v1/responses").count();
        let mem = n15_memory(&fixture).await;
        assert!(remote_calls >= 1, "setup: the compaction took the remote v2 path (no /v1/responses request)");
        assert!(compacted.is_ok(), "the v2 compaction did not retry over the prefix hard-cleared during the remote call: {compacted:?}");
        assert_eq!(reads.get(), 2, "the compaction did not take a fresh history read for its retry");
        assert_eq!(
            kp_retry_occurrences_outside_the_compaction_item(&mem, "kp-retry v2 prompt during the remote call"),
            1,
            "the prompt is missing or twice: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "memory and chat file disagree");
    });
}

/// kp-compact-retry BLOCK (B1), cancel-insert trigger: a new prompt lands during the remote v2
/// call, and its synthetic cancel insert answers the open call inside the summarised prefix.
#[test]
fn kp_compact_retry_remote_v2_cancel_insert_during_the_remote_call_retries_and_installs() {
    n15_local(async {
        let fixture = kp_disc_parallel_pending_fixture(1).await;
        let handle = fixture.session.actor.chat_state_handle.clone();
        kp_retry_v2_session(&fixture, 2).await;
        // The unanswered call (par_b) is not the last item: the repair inserts its result inside
        // the prefix, not at its end.
        handle.push_assistant_response(ConversationItem::assistant("kp-pref note after the open call"));
        let synthetic_in_hook = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let seen = synthetic_in_hook.clone();
        let hook_handle = handle.clone();
        let reads = kp_retry_arm_history_hook(
            1,
            std::rc::Rc::new(move |round: usize| {
                let handle = hook_handle.clone();
                let seen = seen.clone();
                Box::pin(async move {
                    if round == 0 {
                        handle.push_user_message(ConversationItem::user("<user_query>\nkp-pref v2 steer\n</user_query>"));
                        seen.set(kp_disc_result_ids(&handle.get_conversation().await).iter().filter(|id| id.as_str() == "toolu_kp_par_b").count());
                    }
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>
            }),
        );
        let compacted = kp_retry_v2_compact(&fixture).await;
        assert_eq!(synthetic_in_hook.get(), 1, "setup: the prompt's push inserted the synthetic result for the open call");
        let remote_calls = fixture.server.requests().iter().filter(|r| r.path == "/v1/responses").count();
        let mem = n15_memory(&fixture).await;
        assert!(remote_calls >= 1, "setup: the compaction took the remote v2 path (no /v1/responses request)");
        assert!(compacted.is_ok(), "the v2 compaction did not retry over the cancel insert during the remote call: {compacted:?}");
        assert_eq!(reads.get(), 2, "the compaction did not take a fresh history read for its retry");
        assert_eq!(kp_retry_occurrences_outside_the_compaction_item(&mem, "kp-pref v2 steer"), 1, "the steer is missing or twice: {}", kp_disc_kinds(&mem));
        assert_eq!(
            kp_disc_result_ids(&mem).iter().filter(|id| id.as_str() == "toolu_kp_par_b").count(),
            1,
            "the open call's synthetic result is missing or twice: {}",
            kp_disc_kinds(&mem)
        );
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&mem), "memory and chat file disagree");
    });
}

/// kp-compact-retry: only a changed prefix is retried. A compaction whose rewrite the storage did
/// not acknowledge fails after one summary call; a second summary would cost a call and fail the
/// same way.
#[test]
fn kp_compact_retry_unacknowledged_compaction_is_not_retried() {
    n15_local(async {
        let fixture = kp_bud_fixture().await;
        let actor = &fixture.session.actor;
        let window = kp_bud_window_under_estimate(&fixture).await;
        fixture
            .session
            .fail_native_rewrites
            .store(true, std::sync::atomic::Ordering::SeqCst);
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
        fixture.server.enqueue_response("/v1/messages", kp_bud_summary());
        let seen = fixture.server.request_bodies().len();
        let result = actor
            .run_compact_only(
                super::compaction::AutoCompactTriggerInfo {
                    tokens_used: window + 1,
                    context_window: window,
                    percentage: 100,
                    reason_override: None,
                },
                false,
            )
            .await;
        assert!(result.is_err(), "a compaction that did not commit reported success");
        assert_eq!(
            fixture.server.request_bodies().len() - seen,
            1,
            "an unacknowledged compaction was retried"
        );
    });
}
