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
    dependency_reads: usize,
    directory_syncs: usize,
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
            "dependency_verify_read" => {
                if let Some((_, commit)) = open.as_mut() {
                    commit.dependency_reads += 1;
                }
            }
            "dependency_directory_sync" => {
                if let Some((_, commit)) = open.as_mut() {
                    commit.directory_syncs += 1;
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

type CatalogProbe = Arc<dyn Fn(&'static str) -> std::io::Result<()> + Send + Sync>;

/// A Selected Messages session with `tool_count` registered MCP tools, all qualified, one of them
/// (`catalog__lookup`) counting its executions. `probe` sees every storage phase.
async fn catalog_session(
    server: &MockInferenceServer,
    tool_count: usize,
    probe: CatalogProbe,
) -> (NativeHistorySession, Arc<std::sync::atomic::AtomicUsize>) {
    catalog_session_reopening(server, tool_count, probe, None).await
}

/// `catalog_session`, or with `previous` the same session resumed from its directory.
async fn catalog_session_reopening(
    server: &MockInferenceServer,
    tool_count: usize,
    probe: CatalogProbe,
    previous: Option<NativeHistorySession>,
) -> (NativeHistorySession, Arc<std::sync::atomic::AtomicUsize>) {
    assert!(tool_count >= 1);
    crate::session::persistence::set_next_native_projection_probe(probe);
    let session = match previous {
        Some(previous) => NativeHistorySession::resume(server, previous).await,
        None => NativeHistorySession::new(server).await,
    };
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
        let name: &'static str = Box::leak(format!("catalog__filler_{index:03}").into_boxed_str());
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

fn catalog_error_field(
    outcome: &Result<super::types::TurnOutcome, acp::Error>,
    key: &str,
) -> String {
    outcome
        .as_ref()
        .err()
        .and_then(|error| error.data.as_ref())
        .and_then(|data| data.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn catalog_request_has_client_result(body: Option<&Value>) -> bool {
    body.and_then(|body| body["messages"].as_array())
        .is_some_and(|messages| {
            messages
                .iter()
                .flat_map(|message| message["content"].as_array().into_iter().flatten())
                .any(|block| {
                    block["type"] == "tool_result" && block["tool_use_id"] == CATALOG_CALL_ID
                })
        })
}

/// One Selected Messages prompt whose first response searches, then calls one of `tool_count`
/// registered MCP tools; the scripted second response ends the turn.
fn selected_catalog_turn(tool_count: usize) -> CatalogTurn {
    selected_catalog_turn_with(tool_count, None)
}

/// [`selected_catalog_turn`], with the accepted attempt's capture write held for
/// `stall_capture` when set. A Selected session's first native write is its opening
/// generation; its second `before_history_file_sync` barrier belongs to the capture write of
/// the first response's accepted attempt.
fn selected_catalog_turn_with(
    tool_count: usize,
    stall_capture: Option<std::time::Duration>,
) -> CatalogTurn {
    let (sender, receiver) = std::sync::mpsc::channel();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("catalog turn finished"),
                );
                let events = Arc::new(std::sync::Mutex::new(Vec::new()));
                let recorded = events.clone();
                let history_barriers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (session, executions) = catalog_session(
                    &server,
                    tool_count,
                    Arc::new(move |phase| {
                        if phase == "before_history_file_sync"
                            && let Some(stall) = stall_capture
                            && history_barriers.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                == 1
                        {
                            std::thread::sleep(stall);
                        }
                        recorded
                            .lock()
                            .unwrap()
                            .push((phase, std::time::Instant::now()));
                        Ok(())
                    }),
                )
                .await;
                let outcome = run_native_history_prompt(
                    &session.actor,
                    "look the row up in the catalog",
                    "selected-catalog",
                )
                .await;
                let sent: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|request| request.path == "/v1/messages")
                    .collect();
                let commits = catalog_projection_commits(&events.lock().unwrap());
                sender
                    .send(CatalogTurn {
                        code: catalog_error_field(&outcome, "code"),
                        message: catalog_error_field(&outcome, "message"),
                        completed: outcome.is_ok(),
                        primary_requests: sent.len(),
                        client_executions: executions.load(std::sync::atomic::Ordering::SeqCst),
                        continuation_has_client_result: sent.get(1).is_some_and(|request| {
                            catalog_request_has_client_result(request.body.as_ref())
                        }),
                        commits,
                    })
                    .unwrap();
                drop(session);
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
    assert_eq!(
        turn.client_executions, 1,
        "the client call runs exactly once: {turn:?}"
    );
    assert!(
        turn.completed,
        "a Selected search + client turn over {tool_count} tools must complete: code={} message={}",
        turn.code, turn.message
    );
    assert_eq!(
        turn.primary_requests, 2,
        "the continuation must reach its primary request: {turn:?}"
    );
    assert!(
        turn.continuation_has_client_result,
        "the continuation carries the client result: {turn:?}"
    );
    turn
}

/// Longer than the shell's 6 s wait for a native evidence acknowledgement
/// (`sampling_events.rs`, `NativeAttemptEvidence` arm).
const CAPTURE_WRITE_PAST_EVIDENCE_ACK: std::time::Duration =
    std::time::Duration::from_millis(7_000);

/// kp-ih, deterministic: the first capture write outlives the shell's evidence acknowledgement
/// wait, as 150+ catalog schemas do on a loaded disk. The request's unowned `End` then revokes
/// the lease's view while the actor is still persisting the accepted attempt. One tool is
/// enough; catalog size only made the write slow. Before kp-ih the turn was refused
/// `native_history_plan_refused` (`InvalidHistory`: an output member whose link has no view
/// item).
#[test]
fn selected_turn_completes_when_capture_write_outlives_evidence_ack() {
    let turn = selected_catalog_turn_with(1, Some(CAPTURE_WRITE_PAST_EVIDENCE_ACK));
    assert_eq!(
        turn.client_executions, 1,
        "the client call runs exactly once: {turn:?}"
    );
    assert!(
        turn.completed,
        "a capture write slower than the evidence acknowledgement must not refuse the turn: code={} message={}",
        turn.code, turn.message
    );
    assert_eq!(turn.primary_requests, 2, "{turn:?}");
    assert!(turn.continuation_has_client_result, "{turn:?}");
}

#[test]
fn selected_catalog_search_then_client_call_completes_with_one_tool() {
    assert_selected_catalog_turn_completes(1);
}

/// Stated bound: the catalog may add no per-tool barrier to a projection commit. Every eligible
/// schema was made durable by the earlier capture in the same process, so the continuation commit
/// syncs only its new dependencies and reuses the rest.
const CATALOG_COMMIT_SYNC_SLACK: usize = 2;
/// Barriers one continuation projection commit may take regardless of catalog size (11 observed,
/// solo and 6-way, fresh and after a cold resume: the new checkpoint parts, metadata, image,
/// commit record, backup and staging). The ceiling leaves headroom of 3.
const CATALOG_COMMIT_SYNC_CEILING: usize = 14;

/// What the parallel suite checks about a Selected turn over `tool_count` tools whether or not the
/// turn then completes: the client call ran once, the capture and continuation projection commits
/// were both acknowledged, and nothing was refused `Indeterminate`, so the acknowledgement deadline
/// held under whatever load the suite puts on the disk. Returns the continuation commit, which is
/// recorded before the continuation's primary request.
fn assert_selected_catalog_commit_acknowledged(tool_count: usize) -> CatalogProjectionCommit {
    let turn = selected_catalog_turn(tool_count);
    assert_eq!(
        turn.client_executions, 1,
        "the client call runs exactly once: {turn:?}"
    );
    assert!(
        !turn.message.contains("Indeterminate"),
        "a projection commit over {tool_count} tools missed the acknowledgement deadline: {turn:?}"
    );
    let continuation = turn
        .commits
        .get(1)
        .unwrap_or_else(|| panic!("the continuation projection commit was not acknowledged: {turn:?}"))
        .clone();
    assert!(
        continuation.dependency_reads >= continuation.dependency_reuses,
        "every reused dependency is still read back and compared: {continuation:?}"
    );
    eprintln!(
        "SELECTED_CATALOG_ACK tools={tool_count} capture_ms={} continuation_ms={} syncs={} reuses={} reads={} completed={} code={}",
        turn.commits[0].elapsed.as_millis(),
        continuation.elapsed.as_millis(),
        continuation.dependency_syncs,
        continuation.dependency_reuses,
        continuation.dependency_reads,
        turn.completed,
        turn.code
    );
    continuation
}

/// The deadline failure depends on how slow stable storage is, so the barrier count is asserted
/// as well: on a fast disk the old per-commit re-sync of all 300 schemas fits in the deadline,
/// but it is still 300 barriers that a slower or busier disk turns into a refusal. This holds
/// whether or not the turn completes afterwards, so it stays in the parallel suite.
#[test]
fn selected_catalog_continuation_commit_reuses_the_catalog_with_300_tools() {
    let commit = assert_selected_catalog_commit_acknowledged(300);
    assert!(
        commit.dependency_syncs <= CATALOG_COMMIT_SYNC_CEILING,
        "the continuation projection commit re-synced the catalog: {commit:?}"
    );
    assert!(
        commit.dependency_reuses >= 299,
        "every unchanged catalog schema is reused, not re-synced: {commit:?}"
    );
}

/// End to end over 300 tools. Under parallel load the capture write of 300 schemas outlived the
/// shell's evidence acknowledgement wait and the continuation's plan was refused `InvalidHistory`;
/// kp-ih keeps the recorded authorization (see
/// `selected_turn_completes_when_capture_write_outlives_evidence_ack`).
#[test]
fn selected_catalog_search_then_client_call_completes_with_300_tools() {
    assert_selected_catalog_turn_completes(300);
}

#[test]
fn selected_projection_commit_dependency_io_is_flat_in_catalog_size() {
    let small = assert_selected_catalog_commit_acknowledged(1);
    let large = assert_selected_catalog_commit_acknowledged(300);
    assert!(
        large.dependency_syncs <= small.dependency_syncs + CATALOG_COMMIT_SYNC_SLACK,
        "projection commit barriers grew with the catalog: 1 tool {small:?}, 300 tools {large:?}"
    );
    assert!(
        large.dependency_reuses >= 299,
        "every unchanged catalog schema is reused, not re-synced: {large:?}"
    );
    eprintln!(
        "SELECTED_CATALOG_SCALING ack_ms_1={} ack_ms_300={} syncs_1={} syncs_300={} reuses_300={} reads_300={}",
        small.elapsed.as_millis(),
        large.elapsed.as_millis(),
        small.dependency_syncs,
        large.dependency_syncs,
        large.dependency_reuses,
        large.dependency_reads
    );
}

/// Probe for the I/O table: tool counts from the `SELECTED_CATALOG_PROBE_TOOLS` list
/// (comma separated); does nothing when it is unset.
#[test]
fn selected_catalog_io_probe() {
    let Ok(counts) = std::env::var("SELECTED_CATALOG_PROBE_TOOLS") else {
        return;
    };
    for count in counts
        .split(',')
        .map(|count| count.trim().parse::<usize>().unwrap())
    {
        let turn = selected_catalog_turn(count);
        eprintln!(
            "SELECTED_CATALOG_PROBE tools={count} completed={} code={} primary_requests={} commits={}",
            turn.completed,
            turn.code,
            turn.primary_requests,
            turn.commits
                .iter()
                .map(|commit| format!(
                    "[syncs={} reuses={} reads={} ms={}]",
                    commit.dependency_syncs,
                    commit.dependency_reuses,
                    commit.dependency_reads,
                    commit.elapsed.as_millis()
                ))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
}

const PENDING_NEXT_PROMPT: &str = "second prompt after the refusal";
/// Upper bound on each event wait in the refused-projection test; reaching it fails the test
/// through its assertions rather than hanging it.
const PENDING_EVENT_BOUND: std::time::Duration = std::time::Duration::from_secs(120);

/// What a Selected session looks like after its continuation projection was refused
/// `Indeterminate` and the next prompt ran.
#[derive(Debug)]
struct PendingRedrive {
    refused_code: String,
    refused_message: String,
    client_executions: usize,
    next_code: String,
    next_message: String,
    /// (commit counter at the acknowledgement, its after image has the refused turn's client
    /// result, its after image has the next prompt)
    published: Vec<(usize, bool, bool)>,
    published_before_next: usize,
    memory_has_next_prompt: bool,
    chat_file_has_next_prompt: bool,
    /// Times the reconcile logged "native projection rebased onto later items" during the run.
    rebase_logs: usize,
}

/// Refuse a Selected continuation with a write that holds the lock past both acknowledgement
/// waits and then fails, then run the next prompt.
fn selected_pending_redrive() -> PendingRedrive {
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
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                for reply in ["next turn finished", "spare reply"] {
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
                // The held write waits for the refusal instead of sleeping past a guess at the
                // acknowledgement waits, so the test means the same thing if those waits change.
                let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
                let landed = Arc::new(tokio::sync::Notify::new());
                let (counter, dir, log, ran, hold, released, land) = (
                    commits.clone(),
                    session_dir.clone(),
                    published.clone(),
                    executed.clone(),
                    held.clone(),
                    release.clone(),
                    landed.clone(),
                );
                let probe: CatalogProbe = Arc::new(move |phase| {
                    match phase {
                        "before_history_file_sync" => {
                            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let after_client = ran.get().is_some_and(|ran| {
                                ran.load(std::sync::atomic::Ordering::SeqCst) > 0
                            });
                            if after_client && !hold.swap(true, std::sync::atomic::Ordering::SeqCst)
                            {
                                // Storage runs this on a blocking thread, so waiting here holds
                                // the write without stalling the turn that times out on it.
                                let (flag, signal) = &*released;
                                let _released = signal
                                    .wait_timeout_while(
                                        flag.lock().unwrap(),
                                        PENDING_EVENT_BOUND,
                                        |released| !*released,
                                    )
                                    .unwrap();
                                return Err(std::io::Error::other(
                                    "held projection write fails late",
                                ));
                            }
                        }
                        "acknowledgement" => {
                            let native = dir.get().map(|root| walkdir_native_history(root));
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
                                image.contains(CATALOG_CALL_ID),
                                image.contains(PENDING_NEXT_PROMPT),
                            ));
                            land.notify_one();
                        }
                        _ => {}
                    }
                    Ok(())
                });
                let (session, executions) = catalog_session(&server, 2, probe).await;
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
                // The turn has been refused: let the held write fail, then wait for the queued
                // second attempt to publish the refused turn's projection (or give up at the
                // bound and let the assertions report what was published).
                {
                    let (flag, signal) = &*release;
                    *flag.lock().unwrap() = true;
                    signal.notify_all();
                }
                let refused_turn_landed =
                    || published.lock().unwrap().iter().any(|published| published.1);
                let _ = tokio::time::timeout(PENDING_EVENT_BOUND, async {
                    while !refused_turn_landed() {
                        landed.notified().await;
                    }
                })
                .await;
                let published_before_next = published.lock().unwrap().len();
                let next = run_native_history_prompt(
                    &session.actor,
                    PENDING_NEXT_PROMPT,
                    "selected-pending-next",
                )
                .await;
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
                    .send(PendingRedrive {
                        refused_code: catalog_error_field(&refused, "code"),
                        refused_message: catalog_error_field(&refused, "message"),
                        client_executions: executions.load(std::sync::atomic::Ordering::SeqCst),
                        next_code: catalog_error_field(&next, "code"),
                        next_message: catalog_error_field(&next, "message"),
                        published: published.lock().unwrap().clone(),
                        published_before_next,
                        memory_has_next_prompt: memory.contains(PENDING_NEXT_PROMPT),
                        chat_file_has_next_prompt: disk.contains(PENDING_NEXT_PROMPT),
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
    eprintln!("SELECTED_PENDING {observed:?}");
    observed
}

/// The refusal-then-commit is intended (formal's ruling: a late-landing witness, applied once, not
/// a double apply). A Selected continuation whose
/// projection write outlives both acknowledgement waits is refused `Indeterminate`, yet the
/// refused turn's projection (its client result included) still commits: the actor's second
/// attempt stays queued in the persistence actor and lands once the held first attempt fails,
/// before the user sends anything else.
#[test]
fn selected_projection_refused_indeterminate_still_commits() {
    let observed = selected_pending_redrive();
    assert_eq!(observed.client_executions, 1);
    assert_eq!(observed.refused_code, "native_history_compound_refused");
    assert_eq!(
        observed.refused_message,
        "native compound projection refused: Indeterminate"
    );
    assert!(
        observed.published[..observed.published_before_next]
            .iter()
            .any(|published| published.1),
        "the refused turn's projection was published before the next prompt: {observed:?}"
    );
    // The n15 fix (#48) flips what this test used to pin as the n15 defect: the next prompt was
    // refused StaleHistory and reached the chat file but not memory. Now the pending projection
    // reconciles, so the next prompt completes and reaches both memory and the chat file.
    assert_eq!(
        (observed.next_code.as_str(), observed.next_message.as_str()),
        ("", ""),
        "{observed:?}"
    );
    assert!(observed.memory_has_next_prompt, "{observed:?}");
    assert!(observed.chat_file_has_next_prompt, "{observed:?}");
    // The end state above is also reached when the reconcile is a no-op (scratch mutant M3), so
    // pin that the next registration took the reconcile's rebase branch.
    assert_eq!(
        observed.rebase_logs, 1,
        "the next registration did not reconcile the landed projection onto the later prompt: {observed:?}"
    );
}

fn walkdir_native_history(root: &std::path::Path) -> std::path::PathBuf {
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

/// One fresh Selected turn over `tool_count` tools, then the same session resumed from disk with an
/// empty durable-flag table, as in a new process, and its first turn.
#[derive(Debug)]
struct ResumedCatalogTurn {
    fresh: CatalogTurn,
    /// Storage phases seen while the session reopened, before its first prompt.
    open_phases: std::collections::BTreeMap<&'static str, usize>,
    resumed: CatalogTurn,
}

fn catalog_recorder() -> (
    Arc<std::sync::Mutex<Vec<(&'static str, std::time::Instant)>>>,
    CatalogProbe,
) {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = events.clone();
    (
        events,
        Arc::new(move |phase| {
            recorded
                .lock()
                .unwrap()
                .push((phase, std::time::Instant::now()));
            Ok(())
        }),
    )
}

fn selected_catalog_resumed_turn(tool_count: usize) -> ResumedCatalogTurn {
    let (sender, receiver) = std::sync::mpsc::channel();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("catalog turn finished"),
                );
                let (events, probe) = catalog_recorder();
                let (session, executions) = catalog_session(&server, tool_count, probe).await;
                let outcome = run_native_history_prompt(
                    &session.actor,
                    "look the row up in the catalog",
                    "selected-catalog",
                )
                .await;
                let fresh_requests = server.messages_request_count();
                let fresh = CatalogTurn {
                    code: catalog_error_field(&outcome, "code"),
                    message: catalog_error_field(&outcome, "message"),
                    completed: outcome.is_ok(),
                    primary_requests: fresh_requests,
                    client_executions: executions.load(std::sync::atomic::Ordering::SeqCst),
                    continuation_has_client_result: false,
                    commits: catalog_projection_commits(&events.lock().unwrap()),
                };
                // A new process starts with an empty durable-flag table.
                crate::session::storage::jsonl::native_durable::forget_under(session.directory.path());
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("resumed turn finished"),
                );
                let (events, probe) = catalog_recorder();
                let (session, executions) =
                    catalog_session_reopening(&server, tool_count, probe, Some(session)).await;
                let opened = events.lock().unwrap().len();
                let mut open_phases = std::collections::BTreeMap::new();
                for (phase, _) in &events.lock().unwrap()[..opened] {
                    *open_phases.entry(*phase).or_insert(0) += 1;
                }
                let outcome = run_native_history_prompt(
                    &session.actor,
                    "look at the row again",
                    "selected-catalog-resumed",
                )
                .await;
                let resumed = CatalogTurn {
                    code: catalog_error_field(&outcome, "code"),
                    message: catalog_error_field(&outcome, "message"),
                    completed: outcome.is_ok(),
                    primary_requests: server.messages_request_count() - fresh_requests,
                    client_executions: executions.load(std::sync::atomic::Ordering::SeqCst),
                    continuation_has_client_result: false,
                    commits: catalog_projection_commits(&events.lock().unwrap()[opened..]),
                };
                sender
                    .send(ResumedCatalogTurn {
                        fresh,
                        open_phases,
                        resumed,
                    })
                    .unwrap();
                drop(session);
            });
        });
    });
    let turn = receiver.recv().unwrap();
    let first = turn.resumed.commits.first().cloned().unwrap_or_default();
    let fresh_capture = turn.fresh.commits.first().cloned().unwrap_or_default();
    let fresh_continuation = turn.fresh.commits.get(1).cloned().unwrap_or_default();
    eprintln!(
        "SELECTED_CATALOG_RESUME tools={tool_count} fresh_capture_ms={} fresh_capture_syncs={} fresh_continuation_ms={} fresh_continuation_syncs={} fresh_continuation_reads={} fresh_completed={} fresh_code={} fresh_commits={} open={:?} resumed_completed={} resumed_code={} resumed_message={:?} resumed_commits={} first_ms={} first_syncs={} first_dir_syncs={} first_reads={} first_reuses={}",
        fresh_capture.elapsed.as_millis(),
        fresh_capture.dependency_syncs,
        fresh_continuation.elapsed.as_millis(),
        fresh_continuation.dependency_syncs,
        fresh_continuation.dependency_reads,
        turn.fresh.completed,
        turn.fresh.code,
        turn.fresh.commits.len(),
        turn.open_phases,
        turn.resumed.completed,
        turn.resumed.code,
        turn.resumed.message,
        turn.resumed.commits.len(),
        first.elapsed.as_millis(),
        first.dependency_syncs,
        first.directory_syncs,
        first.dependency_reads,
        first.dependency_reuses,
    );
    turn
}

/// Directory barrier bound for the first projection commit of a resumed session. The new process
/// has no durable flags, so it re-syncs every retained dependency file (about 300 here). Those
/// files share two directories (`blobs/`, `history/`), each synced once per commit. The backup,
/// staging, chat mirror, materialized marker and current mirror keep one barrier each, for 7.
const RESUMED_COMMIT_DIRECTORY_SYNC_CEILING: usize = 8;
/// The chat-state acknowledgement deadline for a projection commit.
const PROJECTION_ACK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// A resumed 300-tool Selected session's first commit runs under the 5 s projection deadline, not
/// the capture deadline, so the cold durability work for the retained catalog must not be in it.
/// The open re-establishes the dependencies the visible authority names (verify read, file
/// barrier, one directory barrier per directory, fd stamp) before the session is used, and the
/// first commit then syncs only its new dependencies: no per-retained-dependency term.
#[test]
fn selected_catalog_resumed_session_first_commit_bounds_its_barriers_with_300_tools() {
    let turn = selected_catalog_resumed_turn(300);
    let first = turn
        .resumed
        .commits
        .first()
        .unwrap_or_else(|| panic!("the resumed session acknowledged no projection commit: {turn:?}"));
    assert!(
        !turn.resumed.message.contains("Indeterminate"),
        "the resumed session's first commit missed the acknowledgement deadline: {turn:?}"
    );
    assert!(
        first.elapsed < PROJECTION_ACK_DEADLINE,
        "the resumed session's first commit took {:?}: {turn:?}",
        first.elapsed
    );
    let open_syncs = turn.open_phases.get("dependency_file_sync").copied().unwrap_or(0);
    assert!(
        open_syncs >= 299,
        "the open re-establishes the retained catalog once, outside the window: {turn:?}"
    );
    assert!(
        first.dependency_syncs <= CATALOG_COMMIT_SYNC_CEILING,
        "the first commit after a resume re-synced retained dependencies: {first:?}"
    );
    assert!(
        first.dependency_reads >= 299,
        "the first commit still reads back every reused dependency: {first:?}"
    );
    assert!(
        first.directory_syncs <= RESUMED_COMMIT_DIRECTORY_SYNC_CEILING,
        "the resumed commit synced a directory per dependency: {first:?}"
    );
}

/// Hold-boost end-to-end regression on a Selected Messages row:
/// 1. Dropping the capture ack (`Indeterminate`) while disk commits triggers round 2's FIFO
///    re-read recovery (`read_native_history().await` clears `unavailable` and returns `Ok`
///    with no remaining `Pending` primary).
/// 2. The owned turn refuses cleanly (`native_history_read_refused`), does NOT execute the
///    uncommitted client tool call, does NOT push unlinked `Discovery` items into chat state,
///    and does NOT release held harness content early.
/// 3. Turn-end `flush_stranded_interjections` retains all held items + late resident in custody
///    with original arrival keys preserved and emits `retained_view_unavailable`.
/// 4. The next prompt — ALSO on a Selected row — sends cleanly WITHOUT `InvalidHistory`,
///    releases every held item once, in arrival-key order, after the new user prompt, empties
///    custody and latch, and leaves compaction working.
#[test]
fn hold_boost_dropped_capture_ack_recovers_retains_held_inputs_and_next_selected_avoids_invalid_history() {
    run_hold_boost_dropped_capture_ack_scenario(None);
}

/// Regression for the 5 s `STREAM_DRAIN_TIMEOUT` vs 6 s capture-wait race: when the capture
/// ack drop occurs after `STREAM_DRAIN_TIMEOUT` (5.4 s) while `receipt.lease.is_unavailable()`
/// is still `false`, `turn.rs` must still synchronize on `native_primary_capture_status`,
/// refuse before pushing unlinked `Discovery` items, and keep held harness content in custody
/// across round 2's reload clear via `unavailable_epoch`.
#[test]
fn hold_boost_slow_dropped_capture_ack_past_stream_drain_timeout_retains_and_avoids_invalid_history() {
    run_hold_boost_dropped_capture_ack_scenario(Some(std::time::Duration::from_millis(5_400)));
}

fn run_hold_boost_dropped_capture_ack_scenario(drop_delay: Option<std::time::Duration>) {
    use super::interjection::HeldSource;
    const HUMAN: &str = "HOLD_BOOST held human interjection";
    const DEFERRED: &str = "HOLD_BOOST held deferred followup";
    const STATIONARITY: &str = "HOLD_BOOST held stationarity reminder";
    const LATE_RESIDENT: &str = "HOLD_BOOST late resident before turn end";
    const NEXT_PROMPT: &str = "HOLD_BOOST next selected prompt after recovery";

    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("recovered selected turn ok"),
                );

                // Build a Selected Messages session whose persistence channel commits the first
                // `PersistNativeCheckpointAndAck` cleanly to disk and then drops its ack reply
                // (same Indeterminate fault model as `n12_drop_next_native_ack`).
                let directory = tempfile::tempdir().unwrap();
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(format!(
                        "hold-boost-{}",
                        directory.path().file_name().unwrap().to_string_lossy()
                    )),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                let drop_next_checkpoint_ack =
                    Arc::new(std::sync::atomic::AtomicBool::new(true));
                let dropped_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let drop_flag = drop_next_checkpoint_ack.clone();
                let dropped_counter = dropped_count.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending,
                                respond_to,
                            } if drop_flag.swap(false, std::sync::atomic::Ordering::SeqCst) => {
                                let (disk_tx, disk_rx) = tokio::sync::oneshot::channel();
                                real_tx
                                    .send(PersistenceMsg::PersistNativeCheckpointAndAck {
                                        write,
                                        pending,
                                        respond_to: disk_tx,
                                    })
                                    .unwrap();
                                let actual = disk_rx.await.unwrap();
                                assert!(
                                    actual.is_ok(),
                                    "real adapter must commit before dropping ack: {actual:?}"
                                );
                                if let Some(delay) = drop_delay {
                                    tokio::time::sleep(delay).await;
                                }
                                dropped_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                drop(respond_to);
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));
                let (mut actor_owned, _) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                )
                .await;
                actor_owned.session_info = info;
                actor_owned.max_retries = 0;
                actor_owned.transient_retry_enabled = false;
                actor_owned.memory.flush_config.enabled = false;
                actor_owned.memory.dream_config.enabled = false;
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                actor_owned.chat_state_handle.update_sampling_config(sampling);
                let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                credentials.api_key = Some("test-key".into());
                actor_owned.chat_state_handle.update_credentials(credentials);
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Install running task for Turn 1 and arm the native hold latch.
                let holder1 = tokio::task::spawn_local(std::future::pending::<()>());
                let epoch1 = actor.turn_report.start_next_turn();
                {
                    let mut state = actor.state.lock().await;
                    state.running_task = Some(AgentTask::new_at_epoch(
                        "hold-boost-turn-1",
                        epoch1,
                        holder1.abort_handle(),
                    ));
                }
                actor.arm_native_hold_latch().await;

                // Queue held inputs while latched (checkpoint is None -> unavailable view ->
                // held immediately, matching live/unavailable hold semantics).
                actor
                    .pending_interjections
                    .push(PendingInterjection {
                        text: HUMAN.into(),
                        attachments: Vec::new(),
                    });
                assert!(
                    !actor.drain_interjections_at_safe_point().await,
                    "human interjection must be held in custody"
                );
                actor
                    .hold_or_push_user_item(
                        ConversationItem::system_reminder(DEFERRED),
                        HeldSource::DeferredFollowUp,
                    )
                    .await
                    .unwrap();
                actor
                    .hold_or_push_user_item(
                        ConversationItem::system_reminder(STATIONARITY),
                        HeldSource::StationarityReminder,
                    )
                    .await
                    .unwrap();
                actor
                    .pending_interjections
                    .push(PendingInterjection {
                        text: LATE_RESIDENT.into(),
                        attachments: Vec::new(),
                    });

                // Record expected arrival keys (custody + late resident).
                let mut expected_keys: Vec<u64> = {
                    let state = actor.state.lock().await;
                    state
                        .message_delivery
                        .held_input
                        .entries
                        .iter()
                        .map(|e| e.key.as_u64())
                        .collect()
                };
                expected_keys.extend(
                    actor
                        .pending_interjections
                        .release_view(
                            xai_interjection_core::events::next_occurrence(),
                            |_| true,
                        )
                        .iter()
                        .map(|(k, _)| k.as_u64()),
                );
                expected_keys.sort_unstable();
                assert_eq!(expected_keys.len(), 4);

                // Run Turn 1: capture ack drops (`Indeterminate`), disk commits.
                let turn1 = run_native_history_prompt(
                    &actor,
                    "look the row up in the catalog",
                    "hold-boost-turn-1",
                )
                .await;
                assert_eq!(
                    dropped_count.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "capture checkpoint ack must have been dropped once"
                );
                assert_eq!(
                    catalog_error_field(&turn1, "code"),
                    "native_history_read_refused",
                    "Turn 1 must refuse cleanly, not InvalidHistory: code={} msg={}",
                    catalog_error_field(&turn1, "code"),
                    catalog_error_field(&turn1, "message")
                );
                assert_eq!(
                    executions.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "client tool must not execute after capture failure"
                );

                // Round 2 recovery: FIFO re-read clears `Indeterminate` and C4 rejects orphan.
                let (recovered, epoch_after) = actor
                    .chat_state_handle
                    .read_native_history_with_epoch()
                    .await;
                let recovered = recovered
                    .expect("round 2 FIFO re-read must clear Indeterminate and recover");
                assert!(
                    epoch_after > 0,
                    "unavailable_epoch must have advanced after Indeterminate + reload clear"
                );
                let cp = recovered.checkpoint.expect("recovered checkpoint");
                assert!(
                    !cp.ledger.transitions.iter().any(|t| {
                        t.get("primary_resolution").and_then(|v| v.as_str()) == Some("Pending")
                    }),
                    "C4 must leave no orphan Pending primary"
                );

                // Even after round 2 cleared `unavailable = None`, another safe-point drain on
                // the owning turn MUST still hold (no early release) via `unavailable_epoch` /
                // `retain_for_turn`.
                assert!(
                    !actor.drain_interjections_at_safe_point().await,
                    "safe-point drain on owning turn after round 2 clear must NOT release early"
                );

                // Zero early release & zero unlinked Discovery items in conversation!
                let conv_after_t1 = actor.chat_state_handle.get_conversation().await;
                for needle in [HUMAN, DEFERRED, STATIONARITY, LATE_RESIDENT] {
                    assert!(
                        !conv_after_t1
                            .iter()
                            .any(|item| item.text_content().contains(needle)),
                        "held item `{needle}` must NOT be released early into conversation"
                    );
                }
                assert!(
                    !conv_after_t1
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                    "uncommitted Discovery items must NOT enter conversation"
                );

                // Turn 1 ends -> flush_stranded_interjections retains all 4 items in custody
                // and emits `retained_view_unavailable`.
                holder1.abort();
                actor.state.lock().await.running_task = None;
                let flushed = actor.flush_stranded_interjections().await;
                assert_eq!(flushed, 0, "custody must retain items, not flush them as prompts");
                {
                    let state = actor.state.lock().await;
                    let mut retained_keys: Vec<u64> = state
                        .message_delivery
                        .held_input
                        .entries
                        .iter()
                        .map(|e| e.key.as_u64())
                        .collect();
                    retained_keys.sort_unstable();
                    assert_eq!(
                        retained_keys, expected_keys,
                        "all 4 held/resident keys must remain in custody at turn end"
                    );
                }
                assert!(
                    actor.pending_interjections.is_empty(),
                    "late resident must be folded into custody at turn end"
                );

                // Verify `retained_view_unavailable` host record was persisted.
                let (respond_to, ack) = tokio::sync::oneshot::channel();
                persistence
                    .tx
                    .send(PersistenceMsg::FlushAndAck { respond_to })
                    .unwrap();
                ack.await.unwrap().unwrap();
                let updates = tokio::fs::read_to_string(
                    directory.path().join("updates.jsonl"),
                )
                .await
                .unwrap();
                assert!(
                    updates.contains("retained_view_unavailable"),
                    "turn-end retention must emit retained_view_unavailable host record"
                );

                // Turn 2 (ALSO on a Selected row!): must succeed WITHOUT InvalidHistory,
                // releasing all 4 held items once, in arrival-key order, after NEXT_PROMPT.
                let holder2 = tokio::task::spawn_local(std::future::pending::<()>());
                let epoch2 = actor.turn_report.start_next_turn();
                {
                    let mut state = actor.state.lock().await;
                    state.running_task = Some(AgentTask::new_at_epoch(
                        "hold-boost-turn-2",
                        epoch2,
                        holder2.abort_handle(),
                    ));
                }
                let turn2 =
                    run_native_history_prompt(&actor, NEXT_PROMPT, "hold-boost-turn-2").await;
                holder2.abort();
                assert!(
                    turn2.is_ok(),
                    "next Selected prompt after recovery must succeed without InvalidHistory: code={} msg={}",
                    catalog_error_field(&turn2, "code"),
                    catalog_error_field(&turn2, "message")
                );

                let sent: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|r| r.path == "/v1/messages")
                    .collect();
                assert_eq!(sent.len(), 2, "exactly 2 HTTP requests (Turn 1 + Turn 2)");
                let t2_body = sent[1].body.as_ref().unwrap();
                let t2_text: String = t2_body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|m| m["content"].as_array().into_iter().flatten())
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let prompt_at = t2_text
                    .find(NEXT_PROMPT)
                    .expect("NEXT_PROMPT must be in Turn 2 request");
                let mut positions = Vec::new();
                for needle in [HUMAN, DEFERRED, STATIONARITY, LATE_RESIDENT] {
                    assert_eq!(
                        t2_text.matches(needle).count(),
                        1,
                        "held item `{needle}` must appear exactly once in Turn 2"
                    );
                    let pos = t2_text.find(needle).unwrap();
                    assert!(
                        pos > prompt_at,
                        "held item `{needle}` must appear after NEXT_PROMPT"
                    );
                    positions.push(pos);
                }
                assert!(
                    positions.windows(2).all(|w| w[0] < w[1]),
                    "held items must be released in arrival-key order: {positions:?}"
                );
                {
                    let state = actor.state.lock().await;
                    assert!(
                        state.message_delivery.held_input.entries.is_empty()
                            && state.message_delivery.held_input.latch.is_none(),
                        "custody and latch must be empty after release"
                    );
                }

                // Compaction also succeeds cleanly after recovery!
                let snap = xai_chat_state::CompactionSnapshot::of(
                    &actor.chat_state_handle.get_conversation().await,
                );
                assert_eq!(
                    actor
                        .chat_state_handle
                        .install_compaction(
                            vec![ConversationItem::user("[compacted after hold-boost recovery]")],
                            snap,
                        )
                        .await,
                    xai_chat_state::CompactionInstall::Installed,
                    "compaction must succeed cleanly after recovery"
                );
                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Finding 2 regression (lost `Committed` resolve ack, write never landed on disk) on a Selected
/// Messages row:
/// 1. Capture succeeds and boost status check passes, `record_response_items` pushes Discovery +
///    client `tool_use`, then `resolve_primary_native(Committed)` loses its ack AND the commit
///    write never lands on disk.
/// 2. The shell settles the outcome behind the FIFO barrier, discovers the commit did NOT land
///    (C4 rejected the orphan `Pending` primary), rolls back the uncommitted response items
///    (no unlinked `Discovery`, no unanswered client `tool_use`), refuses cleanly
///    (`native_history_read_refused`, NOT `InvalidHistory`) BEFORE running any client tool, and
///    keeps held harness inputs in custody.
/// 3. Turn-end `flush_stranded_interjections` retains all held items + late resident with
///    `retained_view_unavailable`.
/// 4. The next Selected prompt succeeds WITHOUT `InvalidHistory`, releases held inputs once in
///    arrival-key order after the new prompt, sends no orphaned `tool_use` or synthetic cancel
///    tool result for the uncommitted response on the Turn 2 wire request, and leaves compaction
///    working.
#[test]
fn finding2_lost_commit_ack_never_landed_refuses_before_tools_reconciles_and_next_selected_avoids_invalid_history() {
    use super::interjection::HeldSource;
    const HUMAN: &str = "FINDING2 held human interjection";
    const DEFERRED: &str = "FINDING2 held deferred followup";
    const STATIONARITY: &str = "FINDING2 held stationarity reminder";
    const LATE_RESIDENT: &str = "FINDING2 late resident before turn end";
    const NEXT_PROMPT: &str = "FINDING2 next selected prompt after lost commit ack";

    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse(
                        "recovered selected turn after finding2 ok",
                    ),
                );

                let directory = tempfile::tempdir().unwrap();
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(format!(
                        "finding2-never-landed-{}",
                        directory.path().file_name().unwrap().to_string_lossy()
                    )),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                // Let capture commit cleanly; intercept the primary commit write (`primary:*`),
                // drop BOTH the write (never lands on disk!) and its ack oneshot.
                let drop_next_primary_commit =
                    Arc::new(std::sync::atomic::AtomicBool::new(true));
                let intercepted_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let drop_flag = drop_next_primary_commit.clone();
                let intercepted_counter = intercepted_count.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending: _,
                                respond_to,
                            } if write.transaction.starts_with("primary:")
                                && drop_flag.swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                intercepted_counter
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                drop(respond_to);
                            }
                            PersistenceMsg::PersistNativeGenerationAndAck {
                                write,
                                respond_to,
                            } if write.transaction.starts_with("primary:")
                                && drop_flag.swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                intercepted_counter
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                drop(respond_to);
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));
                let (mut actor_owned, _) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                )
                .await;
                actor_owned.session_info = info;
                actor_owned.max_retries = 0;
                actor_owned.transient_retry_enabled = false;
                actor_owned.memory.flush_config.enabled = false;
                actor_owned.memory.dream_config.enabled = false;
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                actor_owned.chat_state_handle.update_sampling_config(sampling);
                let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                credentials.api_key = Some("test-key".into());
                actor_owned.chat_state_handle.update_credentials(credentials);
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Install running task for Turn 1 and arm the native hold latch.
                let holder1 = tokio::task::spawn_local(std::future::pending::<()>());
                let epoch1 = actor.turn_report.start_next_turn();
                {
                    let mut state = actor.state.lock().await;
                    state.running_task = Some(AgentTask::new_at_epoch(
                        "finding2-turn-1",
                        epoch1,
                        holder1.abort_handle(),
                    ));
                }
                actor.arm_native_hold_latch().await;

                actor
                    .pending_interjections
                    .push(PendingInterjection {
                        text: HUMAN.into(),
                        attachments: Vec::new(),
                    });
                assert!(!actor.drain_interjections_at_safe_point().await);
                actor
                    .hold_or_push_user_item(
                        ConversationItem::system_reminder(DEFERRED),
                        HeldSource::DeferredFollowUp,
                    )
                    .await
                    .unwrap();
                actor
                    .hold_or_push_user_item(
                        ConversationItem::system_reminder(STATIONARITY),
                        HeldSource::StationarityReminder,
                    )
                    .await
                    .unwrap();
                actor
                    .pending_interjections
                    .push(PendingInterjection {
                        text: LATE_RESIDENT.into(),
                        attachments: Vec::new(),
                    });

                let mut expected_keys: Vec<u64> = {
                    let state = actor.state.lock().await;
                    state
                        .message_delivery
                        .held_input
                        .entries
                        .iter()
                        .map(|e| e.key.as_u64())
                        .collect()
                };
                expected_keys.extend(
                    actor
                        .pending_interjections
                        .release_view(
                            xai_interjection_core::events::next_occurrence(),
                            |_| true,
                        )
                        .iter()
                        .map(|(k, _)| k.as_u64()),
                );
                expected_keys.sort_unstable();
                assert_eq!(expected_keys.len(), 4);

                // Run Turn 1: capture commits cleanly, primary commit write never lands & ack drops.
                let turn1 = run_native_history_prompt(
                    &actor,
                    "look the row up in the catalog",
                    "finding2-turn-1",
                )
                .await;
                assert_eq!(
                    intercepted_count.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "primary commit write must have been intercepted once"
                );
                assert_eq!(
                    executions.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "client tool must NOT run when primary commit never landed"
                );
                assert_eq!(
                    catalog_error_field(&turn1, "code"),
                    "native_history_read_refused",
                    "Turn 1 must refuse cleanly, NOT InvalidHistory: code={} msg={}",
                    catalog_error_field(&turn1, "code"),
                    catalog_error_field(&turn1, "message")
                );

                // Recovered native state must have no Pending primary and the primary Rejected.
                let (recovered, epoch_after) = actor
                    .chat_state_handle
                    .read_native_history_with_epoch()
                    .await;
                let recovered = recovered.expect("FIFO re-read must recover");
                assert!(epoch_after > 0, "unavailable_epoch must have advanced");
                let cp = recovered.checkpoint.expect("recovered checkpoint");
                assert!(
                    !cp.ledger.transitions.iter().any(|t| {
                        t.get("primary_resolution").and_then(|v| v.as_str()) == Some("Pending")
                    }),
                    "C4 must leave no orphan Pending primary"
                );
                assert!(
                    cp.ledger.transitions.iter().any(|t| {
                        t.get("primary_resolution").and_then(|v| v.as_str()) == Some("Rejected")
                    }),
                    "orphan primary must be Rejected"
                );

                // Safe-point drain on owning turn must STILL hold (no early release).
                assert!(
                    !actor.drain_interjections_at_safe_point().await,
                    "safe-point drain on owning turn after recovery must NOT release early"
                );

                // Zero unlinked Discovery, zero unanswered client tool_use, zero early release.
                let conv_after_t1 = actor.chat_state_handle.get_conversation().await;
                for needle in [HUMAN, DEFERRED, STATIONARITY, LATE_RESIDENT] {
                    assert!(
                        !conv_after_t1
                            .iter()
                            .any(|item| item.text_content().contains(needle)),
                        "held item `{needle}` must NOT be released early"
                    );
                }
                assert!(
                    !conv_after_t1
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                    "unlinked Discovery from uncommitted response must be reconciled out"
                );
                assert!(
                    !conv_after_t1.iter().any(|item| match item {
                        ConversationItem::Assistant(a) => {
                            a.tool_calls.iter().any(|tc| tc.id.as_ref() == CATALOG_CALL_ID)
                        }
                        _ => false,
                    }),
                    "unanswered client tool_use from uncommitted response must be reconciled out"
                );

                // Turn 1 ends -> flush_stranded_interjections retains all 4 items in custody.
                holder1.abort();
                actor.state.lock().await.running_task = None;
                let flushed = actor.flush_stranded_interjections().await;
                assert_eq!(flushed, 0, "custody must retain items, not flush them as prompts");
                {
                    let state = actor.state.lock().await;
                    let mut retained_keys: Vec<u64> = state
                        .message_delivery
                        .held_input
                        .entries
                        .iter()
                        .map(|e| e.key.as_u64())
                        .collect();
                    retained_keys.sort_unstable();
                    assert_eq!(retained_keys, expected_keys);
                }
                assert!(actor.pending_interjections.is_empty());

                let (respond_to, ack) = tokio::sync::oneshot::channel();
                persistence
                    .tx
                    .send(PersistenceMsg::FlushAndAck { respond_to })
                    .unwrap();
                ack.await.unwrap().unwrap();
                let updates = tokio::fs::read_to_string(
                    directory.path().join("updates.jsonl"),
                )
                .await
                .unwrap();
                assert!(
                    updates.contains("retained_view_unavailable"),
                    "turn-end retention must emit retained_view_unavailable host record"
                );

                // Turn 2 (ALSO on a Selected row!): must succeed WITHOUT InvalidHistory, release
                // all 4 held items once in arrival-key order after NEXT_PROMPT, and send no
                // orphaned tool_use/tool_result from the uncommitted response.
                let holder2 = tokio::task::spawn_local(std::future::pending::<()>());
                let epoch2 = actor.turn_report.start_next_turn();
                {
                    let mut state = actor.state.lock().await;
                    state.running_task = Some(AgentTask::new_at_epoch(
                        "finding2-turn-2",
                        epoch2,
                        holder2.abort_handle(),
                    ));
                }
                let turn2 =
                    run_native_history_prompt(&actor, NEXT_PROMPT, "finding2-turn-2").await;
                holder2.abort();
                assert!(
                    turn2.is_ok(),
                    "next Selected prompt after lost commit ack must succeed without InvalidHistory: code={} msg={}",
                    catalog_error_field(&turn2, "code"),
                    catalog_error_field(&turn2, "message")
                );

                let sent: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|r| r.path == "/v1/messages")
                    .collect();
                assert_eq!(sent.len(), 2, "exactly 2 HTTP requests (Turn 1 + Turn 2)");
                let t2_body = sent[1].body.as_ref().unwrap();
                let t2_json = serde_json::to_string(t2_body).unwrap();
                assert!(
                    !t2_json.contains(CATALOG_CALL_ID),
                    "Turn 2 wire request must not contain uncommitted client tool_use/tool_result: {t2_json}"
                );
                let t2_text: String = t2_body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|m| m["content"].as_array().into_iter().flatten())
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let prompt_at = t2_text
                    .find(NEXT_PROMPT)
                    .expect("NEXT_PROMPT must be in Turn 2 request");
                let mut positions = Vec::new();
                for needle in [HUMAN, DEFERRED, STATIONARITY, LATE_RESIDENT] {
                    assert_eq!(t2_text.matches(needle).count(), 1);
                    let pos = t2_text.find(needle).unwrap();
                    assert!(pos > prompt_at);
                    positions.push(pos);
                }
                assert!(positions.windows(2).all(|w| w[0] < w[1]));
                {
                    let state = actor.state.lock().await;
                    assert!(
                        state.message_delivery.held_input.entries.is_empty()
                            && state.message_delivery.held_input.latch.is_none(),
                        "custody and latch must be empty after release"
                    );
                }

                // Compaction succeeds cleanly afterwards.
                let snap = xai_chat_state::CompactionSnapshot::of(
                    &actor.chat_state_handle.get_conversation().await,
                );
                assert_eq!(
                    actor
                        .chat_state_handle
                        .install_compaction(
                            vec![ConversationItem::user("[compacted after finding2 recovery]")],
                            snap,
                        )
                        .await,
                    xai_chat_state::CompactionInstall::Installed,
                    "compaction must succeed cleanly after finding2 recovery"
                );
                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Finding 2 companion test: when `resolve_primary_native(Committed)` loses its ack (timeout /
/// `Indeterminate`) AFTER the commit write DID land on disk, FIFO settlement recovers `Committed`
/// with intact links and the continuation (client tool + follow-up request) proceeds cleanly.
#[test]
fn finding2_lost_commit_ack_that_landed_proceeds_with_continuation() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse(
                        "continuation after landed commit ack ok",
                    ),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse(
                        "second selected turn after landed commit ok",
                    ),
                );

                let directory = tempfile::tempdir().unwrap();
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(format!(
                        "finding2-landed-{}",
                        directory.path().file_name().unwrap().to_string_lossy()
                    )),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                // Let capture commit cleanly; intercept the primary commit write (`primary:*`),
                // FORWARD it to disk and wait for commit, THEN drop the ack oneshot.
                let drop_next_primary_ack =
                    Arc::new(std::sync::atomic::AtomicBool::new(true));
                let landed_and_dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let drop_flag = drop_next_primary_ack.clone();
                let landed_counter = landed_and_dropped.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending,
                                respond_to,
                            } if write.transaction.starts_with("primary:")
                                && drop_flag.swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                let (disk_tx, disk_rx) = tokio::sync::oneshot::channel();
                                real_tx
                                    .send(PersistenceMsg::PersistNativeCheckpointAndAck {
                                        write,
                                        pending,
                                        respond_to: disk_tx,
                                    })
                                    .unwrap();
                                let actual = disk_rx.await.unwrap();
                                assert!(
                                    actual.is_ok(),
                                    "primary commit must land before dropping ack: {actual:?}"
                                );
                                landed_counter
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                drop(respond_to);
                            }
                            PersistenceMsg::PersistNativeGenerationAndAck {
                                write,
                                respond_to,
                            } if write.transaction.starts_with("primary:")
                                && drop_flag.swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                let (disk_tx, disk_rx) = tokio::sync::oneshot::channel();
                                real_tx
                                    .send(PersistenceMsg::PersistNativeGenerationAndAck {
                                        write,
                                        respond_to: disk_tx,
                                    })
                                    .unwrap();
                                let actual = disk_rx.await.unwrap();
                                assert!(
                                    actual.is_ok(),
                                    "primary commit must land before dropping ack: {actual:?}"
                                );
                                landed_counter
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                drop(respond_to);
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));
                let (mut actor_owned, _) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                )
                .await;
                actor_owned.session_info = info;
                actor_owned.max_retries = 0;
                actor_owned.transient_retry_enabled = false;
                actor_owned.memory.flush_config.enabled = false;
                actor_owned.memory.dream_config.enabled = false;
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                actor_owned.chat_state_handle.update_sampling_config(sampling);
                let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                credentials.api_key = Some("test-key".into());
                actor_owned.chat_state_handle.update_credentials(credentials);
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Turn 1: primary commit lands on disk, then its ack is dropped -> continuation
                // must STILL proceed, executing the client tool and completing the turn cleanly!
                let turn1 = run_native_history_prompt(
                    &actor,
                    "look the row up in the catalog",
                    "finding2-landed-turn-1",
                )
                .await;
                assert_eq!(
                    landed_and_dropped.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "primary commit ack must have been dropped after landing"
                );
                assert!(
                    turn1.is_ok(),
                    "timed-out commit that DID land must proceed cleanly: code={} msg={}",
                    catalog_error_field(&turn1, "code"),
                    catalog_error_field(&turn1, "message")
                );
                assert_eq!(
                    executions.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "client tool must execute when landed primary commit recovers"
                );
                let sent_after_t1: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|r| r.path == "/v1/messages")
                    .collect();
                assert_eq!(
                    sent_after_t1.len(),
                    2,
                    "Turn 1 must send both initial request and continuation request"
                );
                let recovered = actor
                    .chat_state_handle
                    .read_native_history()
                    .await
                    .expect("native history must be readable after landed commit recovery");
                let cp = recovered.checkpoint.expect("recovered checkpoint");
                assert!(
                    cp.ledger.transitions.iter().any(|t| {
                        t.get("primary_resolution").and_then(|v| v.as_str()) == Some("Committed")
                    }),
                    "recovered checkpoint must keep Committed primary"
                );
                assert!(
                    !cp.active.view_links.is_empty(),
                    "recovered Committed primary must have intact active view_links"
                );

                // Turn 2 (Selected) also succeeds cleanly.
                let turn2 = run_native_history_prompt(
                    &actor,
                    "follow up after landed commit",
                    "finding2-landed-turn-2",
                )
                .await;
                assert!(
                    turn2.is_ok(),
                    "next Selected prompt after landed commit must succeed: code={} msg={}",
                    catalog_error_field(&turn2, "code"),
                    catalog_error_field(&turn2, "message")
                );

                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Finding 2 multi-request `LivePending`-closing continuation regression:
/// 1. Request 1 opens a `LivePending` `server_tool_use` + calls `catalog__lookup` (`toolu_req1`),
///    and commits cleanly. `catalog__lookup` executes once and produces its `ToolResult`.
/// 2. Request 2 returns the closing `tool_search_tool_result` + a second client `tool_use`
///    (`toolu_req2_must_not_run`). Capture commits cleanly, `record_response_items` pushes
///    Request 2's items, and Request 2's `primary:*` commit write NEVER lands on disk + ack drops.
/// 3. Turn 1 settles behind FIFO, rolls back Request 2's slice while keeping Request 1's committed
///    `view_links` and `ToolResult` intact, refuses with `native_history_read_refused` BEFORE
///    running `toolu_req2_must_not_run`, and retains held inputs.
/// 4. The rollback removes Request 2's closing result alone (remove-both: its server call is
///    committed) and the Rejected arm undoes the closer's continuation join, so the one surviving
///    Discovery is Request 1's `server_tool_use` and its ledger group is `LivePending` again.
/// 5. Turn 2 (`Selected`) succeeds cleanly WITHOUT `InvalidHistory`: its user text follows the
///    unanswered `server_tool_use`, so the Messages encoder drops that lone call from the request
///    (`drop_lone_server_tool_uses`) while stored history keeps it. The Turn 2 wire request has no
///    unanswered `server_tool_use`, no `toolu_req2_must_not_run`, and no synthetic cancel result.
#[test]
fn finding2_live_pending_closing_request_lost_commit_ack_never_landed_preserves_req1_and_next_selected_ok()
{
    const REQ1_CALL_ID: &str = "toolu_finding2_req1_ok";
    const REQ2_CALL_ID: &str = "toolu_finding2_req2_must_not_run";
    const LIVE_SRV_ID: &str = "srvtoolu_finding2_live_pending";

    let req1_frames = vec![
        json!({"type":"message_start","message":{
            "id":"msg_f2_lp_req1","type":"message","role":"assistant","model":"test",
            "content":[],"stop_reason":null,"usage":{"input_tokens":9,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"server_tool_use","id":LIVE_SRV_ID,
            "name":"tool_search_tool_bm25","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{
            "type":"input_json_delta","partial_json":"{\"query\":\"live pending\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"tool_use","id":REQ1_CALL_ID,"name":"catalog__lookup","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{
            "type":"input_json_delta","partial_json":"{\"target\":\"req1\"}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
            "usage":{"input_tokens":9,"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ];
    let req2_frames = vec![
        json!({"type":"message_start","message":{
            "id":"msg_f2_lp_req2","type":"message","role":"assistant","model":"test",
            "content":[],"stop_reason":null,"usage":{"input_tokens":12,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"tool_search_tool_result","tool_use_id":LIVE_SRV_ID,
            "content":{"type":"tool_search_tool_search_result","tool_references":[
                {"type":"tool_reference","tool_name":"catalog__lookup"}]}}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"tool_use","id":REQ2_CALL_ID,"name":"catalog__lookup","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{
            "type":"input_json_delta","partial_json":"{\"target\":\"req2\"}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
            "usage":{"input_tokens":12,"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ];

    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response("/v1/messages", native_history_script(req1_frames));
                server.enqueue_response("/v1/messages", native_history_script(req2_frames));
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse(
                        "turn 2 after live-pending closing commit loss ok",
                    ),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse(
                        "turn 3 after live-pending closing commit loss ok",
                    ),
                );

                let directory = tempfile::tempdir().unwrap();
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(format!(
                        "finding2-lp-{}",
                        directory.path().file_name().unwrap().to_string_lossy()
                    )),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                // Let Request 1's primary commit pass cleanly; intercept Request 2's `primary:*`
                // commit write (the 2nd `primary:` write) and drop BOTH write + ack.
                let primary_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let dropped_req2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let primary_counter = primary_seen.clone();
                let dropped_counter = dropped_req2.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending,
                                respond_to,
                            } if write.transaction.starts_with("primary:") => {
                                let n = primary_counter
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                if n == 1 {
                                    dropped_counter
                                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    drop(respond_to);
                                } else {
                                    let _ = real_tx.send(
                                        PersistenceMsg::PersistNativeCheckpointAndAck {
                                            write,
                                            pending,
                                            respond_to,
                                        },
                                    );
                                }
                            }
                            PersistenceMsg::PersistNativeGenerationAndAck { write, respond_to }
                                if write.transaction.starts_with("primary:") =>
                            {
                                let n = primary_counter
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                if n == 1 {
                                    dropped_counter
                                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    drop(respond_to);
                                } else {
                                    let _ = real_tx.send(
                                        PersistenceMsg::PersistNativeGenerationAndAck {
                                            write,
                                            respond_to,
                                        },
                                    );
                                }
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));
                let (mut actor_owned, _) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                )
                .await;
                actor_owned.session_info = info;
                actor_owned.max_retries = 0;
                actor_owned.transient_retry_enabled = false;
                actor_owned.memory.flush_config.enabled = false;
                actor_owned.memory.dream_config.enabled = false;
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampler::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                actor_owned.chat_state_handle.update_sampling_config(sampling);
                let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                credentials.api_key = Some("test-key".into());
                actor_owned.chat_state_handle.update_credentials(credentials);
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Turn 1: Request 1 commits LivePending + runs REQ1_CALL_ID; Request 2 closes it
                // and loses its commit write + ack.
                let turn1 = run_native_history_prompt(
                    &actor,
                    "open live pending then close",
                    "finding2-lp-turn-1",
                )
                .await;
                assert_eq!(
                    dropped_req2.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "Request 2's primary commit write must have been dropped once"
                );
                assert_eq!(
                    executions.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "REQ1_CALL_ID runs once, REQ2_CALL_ID must NOT run"
                );
                assert_eq!(
                    catalog_error_field(&turn1, "code"),
                    "native_history_read_refused",
                    "Turn 1 must refuse cleanly, NOT InvalidHistory: code={} msg={}",
                    catalog_error_field(&turn1, "code"),
                    catalog_error_field(&turn1, "message")
                );

                // Request 1's committed call + result survive; Request 2's closing result + tool_use
                // are rolled back.
                let conv_after_t1 = actor.chat_state_handle.get_conversation().await;
                assert!(
                    conv_after_t1.iter().any(|item| match item {
                        ConversationItem::Assistant(a) => {
                            a.tool_calls.iter().any(|tc| tc.id.as_ref() == REQ1_CALL_ID)
                        }
                        _ => false,
                    }),
                    "Request 1's committed Assistant(tool_use) must survive"
                );
                assert!(
                    conv_after_t1.iter().any(|item| match item {
                        ConversationItem::ToolResult(r) => r.tool_call_id == REQ1_CALL_ID,
                        _ => false,
                    }),
                    "Request 1's ToolResult must survive"
                );
                assert!(
                    !conv_after_t1.iter().any(|item| match item {
                        ConversationItem::Assistant(a) => {
                            a.tool_calls.iter().any(|tc| tc.id.as_ref() == REQ2_CALL_ID)
                        }
                        _ => false,
                    }),
                    "Request 2's uncommitted Assistant(tool_use) must be rolled back"
                );
                let discovery_count = conv_after_t1
                    .iter()
                    .filter(|item| matches!(item, ConversationItem::Discovery { .. }))
                    .count();
                assert_eq!(
                    discovery_count, 1,
                    "only Request 1's committed server_tool_use Discovery may remain (Request 2's unlinked tool_search_tool_result must be rolled back)"
                );
                let surviving = conv_after_t1
                    .iter()
                    .find_map(|item| match item {
                        ConversationItem::Discovery { item } => Some(item),
                        _ => None,
                    })
                    .expect("one Discovery survives");
                assert_eq!(
                    (surviving.kind(), surviving.call_id()),
                    (
                        xai_grok_sampling_types::tool_search::ToolSearchKind::ServerToolUse,
                        Some(LIVE_SRV_ID)
                    ),
                    "the surviving Discovery is Request 1's server_tool_use, not its result"
                );

                // Turn 2 (Selected) must succeed WITHOUT InvalidHistory!
                let turn2 = run_native_history_prompt(
                    &actor,
                    "next selected turn after live-pending closing loss",
                    "finding2-lp-turn-2",
                )
                .await;
                assert!(
                    turn2.is_ok(),
                    "Turn 2 Selected prompt must succeed without InvalidHistory: code={} msg={}",
                    catalog_error_field(&turn2, "code"),
                    catalog_error_field(&turn2, "message")
                );
                let requests: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|r| r.path == "/v1/messages")
                    .collect();
                assert_eq!(requests.len(), 3, "expected req1, req2, and turn 2 req");
                let turn2_body = serde_json::to_string(&requests[2].body).unwrap();
                assert!(
                    !turn2_body.contains(REQ2_CALL_ID),
                    "Turn 2 wire request must not contain rolled-back REQ2_CALL_ID: {turn2_body}"
                );
                assert!(
                    !turn2_body.contains("Tool execution was cancelled by the user"),
                    "Turn 2 wire request must not contain synthetic cancel tool result: {turn2_body}"
                );
                let turn2_json = requests[2].body.clone().expect("turn 2 body");
                let blocks: Vec<&serde_json::Value> = turn2_json["messages"]
                    .as_array()
                    .expect("turn 2 body has messages")
                    .iter()
                    .filter_map(|message| message["content"].as_array())
                    .flatten()
                    .collect();
                let has_block = |kind: &str, field: &str| {
                    blocks
                        .iter()
                        .any(|block| block["type"] == kind && block[field] == LIVE_SRV_ID)
                };
                assert!(
                    !has_block("server_tool_use", "id")
                        || has_block("tool_search_tool_result", "tool_use_id"),
                    "Turn 2 wire request must not carry an unanswered server_tool_use for {LIVE_SRV_ID}: {turn2_body}"
                );
                let checkpoint = actor
                    .chat_state_handle
                    .read_native_history()
                    .await
                    .expect("native read after turn 2")
                    .checkpoint
                    .expect("a checkpoint after turn 2");
                let group = checkpoint
                    .ledger
                    .groups
                    .iter()
                    .find(|group| group.validated_join.as_deref() == Some(LIVE_SRV_ID))
                    .expect("S's ledger group");
                assert_eq!(
                    (group.state.as_str(), group.members.len()),
                    ("LivePending", 1),
                    "the rejected closer's join is undone: S's group is LivePending with only its call: {group:?}"
                );
                assert_eq!(
                    checkpoint.ledger.lifecycle.groups.get(&group.key),
                    Some(&group.state)
                );

                // formal B1 (lab 469e5b6): the session must not wedge on a later Selected
                // request either. Shape E (the same exchange re-closing S after the Rejected
                // closer) is not reachable here: the turn refuses on the Rejected primary and
                // every later request is a fresh prompt, so S is dropped from the wire and no
                // server can re-close it. The re-close projection is pinned in chat-state
                // (native_rejected_closer_reclose_then_selected_projection_accepts).
                let turn3 = run_native_history_prompt(
                    &actor,
                    "third selected turn after live-pending closing loss",
                    "finding2-lp-turn-3",
                )
                .await;
                assert!(
                    turn3.is_ok(),
                    "Turn 3 Selected prompt must succeed: code={} msg={}",
                    catalog_error_field(&turn3, "code"),
                    catalog_error_field(&turn3, "message")
                );
                let requests: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|r| r.path == "/v1/messages")
                    .collect();
                assert_eq!(requests.len(), 4, "expected req1, req2, turn 2 and turn 3 reqs");
                let turn3_body = serde_json::to_string(&requests[3].body).unwrap();
                assert!(
                    !turn3_body.contains(REQ2_CALL_ID),
                    "Turn 3 wire request must not contain rolled-back REQ2_CALL_ID: {turn3_body}"
                );

                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Finding 2 / T3 review finding 5: shell-only >6 s primary-wait timeout where the actor still
/// commits cleanly inside its 5 s `primary_write` deadline (`unavailable_epoch` stays 0).
///
/// Triggered deterministically via FIFO queuing:
/// 1. Capture write lands cleanly, holds ack for 250 ms while `turn.rs` enqueues
///    `NativePrimaryCaptureStatus`, then enqueues `reload_native_history_from_disk()` right behind
///    it before forwarding the capture ack.
/// 2. `ReloadNativeHistoryFromDisk` sleeps 3.5 s (< 5 s `reload_read`), blocking `ResolveNativePrimary`
///    behind it in FIFO order while `turn.rs`'s 6 s shell timeout clock is already running.
/// 3. `ResolveNativePrimary` then sleeps 3.5 s (< 5 s `primary_write`) before committing cleanly.
/// 4. At ~6 s the shell's wait expires with `pin_on_shell_timeout = false` (no eager pin);
///    `settle_native_primary_commit` awaits behind FIFO and sees `Ok(Committed)` at ~7 s with
///    `unavailable_epoch == 0`.
/// 5. Continuation runs (`catalog__lookup` executes once) and the queued human interjection
///    releases IN THE SAME TURN (present in the Turn 1 continuation wire request).
#[test]
fn finding2_shell_6s_timeout_clean_actor_commit_releases_held_input_same_turn() {
    const HELD_SAME_TURN: &str = "FINDING2_6S_CLEAN_SAME_TURN_RELEASE_INPUT";

    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse(
                        "same-turn continuation after >6s shell wait ok",
                    ),
                );

                let directory = tempfile::tempdir().unwrap();
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(format!(
                        "finding2-shell-6s-{}",
                        directory.path().file_name().unwrap().to_string_lossy()
                    )),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                let actor_slot: Arc<std::sync::OnceLock<Arc<SessionActor>>> =
                    Arc::new(std::sync::OnceLock::new());
                let delay_capture = Arc::new(std::sync::atomic::AtomicBool::new(true));
                let delay_next_reload_read = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let delay_primary = Arc::new(std::sync::atomic::AtomicBool::new(true));
                let reload_delayed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let primary_delayed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let actor_slot_proxy = actor_slot.clone();
                let delay_capture_flag = delay_capture.clone();
                let delay_reload_flag = delay_next_reload_read.clone();
                let delay_primary_flag = delay_primary.clone();
                let reload_counter = reload_delayed_count.clone();
                let primary_counter = primary_delayed_count.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending,
                                respond_to,
                            } if !write.transaction.starts_with("primary:")
                                && delay_capture_flag
                                    .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                let (disk_tx, disk_rx) = tokio::sync::oneshot::channel();
                                real_tx
                                    .send(PersistenceMsg::PersistNativeCheckpointAndAck {
                                        write,
                                        pending,
                                        respond_to: disk_tx,
                                    })
                                    .unwrap();
                                let actual = disk_rx.await.unwrap();
                                assert!(actual.is_ok(), "capture must commit: {actual:?}");
                                // Let `turn.rs` finish stream drain and enqueue
                                // `NativePrimaryCaptureStatus` behind this capture command.
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                delay_reload_flag
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                let session_actor = actor_slot_proxy
                                    .get()
                                    .expect("session actor registered before turn")
                                    .clone();
                                // Arm the hold latch NOW (while the real checkpoint is on disk and
                                // BEFORE the 6 s shell timeout fires) and enqueue the held human
                                // input so any eager pin on the 6 s shell timeout would trap it.
                                session_actor.arm_native_hold_latch_at_epoch(0).await;
                                session_actor.pending_interjections.push(PendingInterjection {
                                    text: HELD_SAME_TURN.into(),
                                    attachments: Vec::new(),
                                });
                                let chat_handle = session_actor.chat_state_handle.clone();
                                tokio::task::spawn_local(async move {
                                    let res = chat_handle.reload_native_history_from_disk().await;
                                    assert!(res.is_ok(), "queued reload must succeed cleanly: {res:?}");
                                });
                                let _ = respond_to.send(actual);
                            }
                            PersistenceMsg::PersistNativeGenerationAndAck {
                                write,
                                respond_to,
                            } if !write.transaction.starts_with("primary:")
                                && delay_capture_flag
                                    .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                let (disk_tx, disk_rx) = tokio::sync::oneshot::channel();
                                real_tx
                                    .send(PersistenceMsg::PersistNativeGenerationAndAck {
                                        write,
                                        respond_to: disk_tx,
                                    })
                                    .unwrap();
                                let actual = disk_rx.await.unwrap();
                                assert!(actual.is_ok(), "capture must commit: {actual:?}");
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                                delay_reload_flag
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                let session_actor = actor_slot_proxy
                                    .get()
                                    .expect("session actor registered before turn")
                                    .clone();
                                session_actor.arm_native_hold_latch_at_epoch(0).await;
                                session_actor.pending_interjections.push(PendingInterjection {
                                    text: HELD_SAME_TURN.into(),
                                    attachments: Vec::new(),
                                });
                                let chat_handle = session_actor.chat_state_handle.clone();
                                tokio::task::spawn_local(async move {
                                    let res = chat_handle.reload_native_history_from_disk().await;
                                    assert!(res.is_ok(), "queued reload must succeed cleanly: {res:?}");
                                });
                                let _ = respond_to.send(actual);
                            }
                            PersistenceMsg::ReadNativeHistory { respond_to }
                                if delay_reload_flag
                                    .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                reload_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                tokio::time::sleep(std::time::Duration::from_millis(3_500)).await;
                                let _ =
                                    real_tx.send(PersistenceMsg::ReadNativeHistory { respond_to });
                            }
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending,
                                respond_to,
                            } if write.transaction.starts_with("primary:")
                                && delay_primary_flag
                                    .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                primary_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                tokio::time::sleep(std::time::Duration::from_millis(3_500)).await;
                                let _ = real_tx.send(
                                    PersistenceMsg::PersistNativeCheckpointAndAck {
                                        write,
                                        pending,
                                        respond_to,
                                    },
                                );
                            }
                            PersistenceMsg::PersistNativeGenerationAndAck {
                                write,
                                respond_to,
                            } if write.transaction.starts_with("primary:")
                                && delay_primary_flag
                                    .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                primary_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                tokio::time::sleep(std::time::Duration::from_millis(3_500)).await;
                                let _ = real_tx.send(
                                    PersistenceMsg::PersistNativeGenerationAndAck {
                                        write,
                                        respond_to,
                                    },
                                );
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));
                let (mut actor_owned, _) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                )
                .await;
                actor_owned.session_info = info;
                actor_owned.max_retries = 0;
                actor_owned.transient_retry_enabled = false;
                actor_owned.memory.flush_config.enabled = false;
                actor_owned.memory.dream_config.enabled = false;
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                actor_owned.chat_state_handle.update_sampling_config(sampling);
                let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                credentials.api_key = Some("test-key".into());
                actor_owned.chat_state_handle.update_credentials(credentials);
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let _ = actor_slot.set(actor.clone());
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Install running task for Turn 1 (latch will be armed after capture lands on disk
                // and before the 6 s shell wait expires).
                let holder1 = tokio::task::spawn_local(std::future::pending::<()>());
                let epoch1 = actor.turn_report.start_next_turn();
                {
                    let mut state = actor.state.lock().await;
                    state.running_task = Some(AgentTask::new_at_epoch(
                        "finding2-shell-6s-turn-1",
                        epoch1,
                        holder1.abort_handle(),
                    ));
                }

                let started = tokio::time::Instant::now();
                let turn1 = run_native_history_prompt(
                    &actor,
                    "look up with >6s shell wait and clean actor commit",
                    "finding2-shell-6s-turn-1",
                )
                .await;
                let elapsed = started.elapsed();

                assert!(
                    turn1.is_ok(),
                    "Turn 1 must succeed after >6 s shell wait settles cleanly as Committed: code={} msg={}",
                    catalog_error_field(&turn1, "code"),
                    catalog_error_field(&turn1, "message")
                );
                assert!(
                    elapsed >= std::time::Duration::from_secs(6),
                    "test must actually exceed the 6 s shell primary wait (elapsed={elapsed:?})"
                );
                assert_eq!(
                    reload_delayed_count.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "queued reload must have delayed actor FIFO"
                );
                assert_eq!(
                    primary_delayed_count.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "primary write must have been delayed cleanly inside actor 5 s timeout"
                );
                assert_eq!(
                    executions.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "client tool must execute once after clean slow-landing commit"
                );
                let (read_after, epoch_after) = actor
                    .chat_state_handle
                    .read_native_history_with_epoch()
                    .await;
                assert!(
                    read_after.is_ok(),
                    "native history must remain available: {read_after:?}"
                );
                assert_eq!(
                    epoch_after, 0,
                    "clean slow commit within actor's 5 s timeout must NOT bump unavailable_epoch"
                );
                // Held input must have released IN THE SAME TURN (present in Turn 1's continuation
                // wire request 2 and drained from custody/pending_interjections).
                let requests: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|r| r.path == "/v1/messages")
                    .collect();
                assert_eq!(
                    requests.len(),
                    2,
                    "expected request 1 + same-turn continuation request 2"
                );
                let cont_body = serde_json::to_string(&requests[1].body).unwrap();
                assert!(
                    cont_body.contains(HELD_SAME_TURN),
                    "held human interjection must release IN THE SAME TURN (present in continuation request 2 wire body): {cont_body}"
                );
                {
                    let state = actor.state.lock().await;
                    assert!(
                        state.message_delivery.held_input.entries.is_empty(),
                        "no held input may remain stranded after clean same-turn release"
                    );
                }

                holder1.abort();
                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Real-filesystem `JsonlStorageAdapter` crash/restart test:
/// 1. Turn 1 runs on a Selected row with real on-disk `JsonlStorageAdapter`, persists the
///    uncommitted `[Discovery, Assistant(tool_use: catalog__lookup)]` slice to `chat_history.jsonl`,
///    and simulates a hard crash before the `Pending` primary commit lands (Window (a)).
/// 2. Rewrites `chat_history.jsonl` with non-canonical JSONL spacing (still newline-terminated) so
///    `JsonlStorageAdapter::load_session` produces a `LoadedHistoryPin` whose raw digest differs
///    from `canonical_before`, stressing `load_disk_baseline` + `disk_pin` + `ChatState::new`
///    dangling-tool-call repair against `JsonlStorageAdapter::persist_native_rewrite_and_ack`.
/// 3. Restarts via `JsonlStorageAdapter::load_session` + `ChatStateActor::spawn` with the real
///    `LoadedHistoryPin`, then runs `spawn::sync_spawned_conversation_after_bootstrap` +
///    `spawn::install_spawned_conversation` (the real `spawn_session_actor` bring-up seam).
/// 4. Asserts the uncommitted slice and load-synthesized `ToolResult` are gone from memory and disk,
///    Turn 2 Selected succeeds with NO `InvalidHistory` and NO `catalog__lookup` on the wire, and
///    real on-disk compaction installs cleanly.
#[test]
fn finding2_shell_real_jsonl_restart_noncanonical_dangling_tool_use_recovers_and_selected_turn_ok() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                use crate::session::storage::StorageAdapter as _;

                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse(
                        "real jsonl restart turn 2 selected ok",
                    ),
                );

                let directory = tempfile::tempdir().unwrap();
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(format!(
                        "finding2-real-jsonl-restart-{}",
                        directory.path().file_name().unwrap().to_string_lossy()
                    )),
                    cwd: "/tmp".into(),
                };

                // Phase 1: run Turn 1 and simulate a hard process crash right when the primary
                // commit write arrives (after `record_response_items` appended the slice to disk).
                {
                    let persistence = crate::session::persistence::new_with_explicit_dir(
                        &info,
                        directory.path().to_path_buf(),
                        acp::ModelId::new("test"),
                        xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                        "test".into(),
                        crate::session::persistence::ExplicitSessionOpen::New {
                            identity: None,
                            next_trace_turn: None,
                        },
                    )
                    .await
                    .unwrap();

                    let (crash_tx, crash_rx) = tokio::sync::oneshot::channel::<()>();
                    let crash_tx_slot = Arc::new(std::sync::Mutex::new(Some(crash_tx)));
                    let (proxy_tx, mut proxy_rx) =
                        tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                    let real_tx = persistence.tx.clone();
                    let crash_tx_proxy = crash_tx_slot.clone();
                    let mut tasks = Vec::new();
                    tasks.push(tokio::task::spawn_local(async move {
                        let mut crashed = false;
                        while let Some(msg) = proxy_rx.recv().await {
                            if crashed {
                                // Simulate dead process: drop all post-crash persistence ops.
                                continue;
                            }
                            match msg {
                                PersistenceMsg::PersistNativeCheckpointAndAck { write, .. }
                                | PersistenceMsg::PersistNativeGenerationAndAck { write, .. }
                                    if write.transaction.starts_with("primary:") =>
                                {
                                    // Flush already-queued `record_response_items` appends to disk,
                                    // then signal the crash WITHOUT forwarding the primary commit.
                                    let (ftx, frx) = tokio::sync::oneshot::channel();
                                    let _ = real_tx.send(PersistenceMsg::FlushAndAck {
                                        respond_to: ftx,
                                    });
                                    let _ = frx.await;
                                    crashed = true;
                                    if let Some(tx) = crash_tx_proxy.lock().unwrap().take() {
                                        let _ = tx.send(());
                                    }
                                }
                                other => {
                                    let _ = real_tx.send(other);
                                }
                            }
                        }
                    }));

                    let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                    tasks.push(tokio::task::spawn_local(async move {
                        while let Some(message) = gateway_rx.recv().await {
                            if let xai_acp_lib::AcpClientMessage::SessionNotification(args) =
                                message
                            {
                                let _ = args.response_tx.send(Ok(()));
                            }
                        }
                    }));
                    let (mut actor_owned, _) = create_test_actor_with_chat_persistence(
                        0,
                        256_000,
                        85,
                        gateway_tx,
                        persistence.tx.clone(),
                        Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                            proxy_tx,
                        )),
                    )
                    .await;
                    actor_owned.session_info = info.clone();
                    actor_owned.max_retries = 0;
                    actor_owned.transient_retry_enabled = false;
                    actor_owned.memory.flush_config.enabled = false;
                    actor_owned.memory.dream_config.enabled = false;
                    actor_owned.memory.save_on_end = false;
                    let (manager, _models) = manager_with_entries();
                    let mut entry = super::support::entry_with_search_flag("test", true);
                    entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                    entry.api_base_url = Some(server.url());
                    entry.api_key = Some("test-key".into());
                    manager.insert_test_entry("test", entry);
                    manager.set_current_model_id(acp::ModelId::new("test"));
                    actor_owned.models_manager = manager;
                    let mut sampling = actor_owned
                        .chat_state_handle
                        .get_sampling_config()
                        .await
                        .unwrap();
                    sampling.base_url = server.url();
                    sampling.model = "test".into();
                    sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                    sampling.max_completion_tokens = Some(4096);
                    sampling.max_retries = Some(0);
                    sampling.supports_search_tool = true;
                    actor_owned.chat_state_handle.update_sampling_config(sampling);
                    let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                    credentials.api_key = Some("test-key".into());
                    actor_owned.chat_state_handle.update_credentials(credentials);
                    let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                    actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                        config.clone(),
                        xai_grok_sampler::RetryPolicy {
                            max_retries: 0,
                            ..Default::default()
                        },
                        sampler_tx,
                    );
                    actor_owned.attach_non_interactive.set(true);
                    actor_owned.mcp_state.lock().await.finish_init();
                    actor_owned.mcp_state.lock().await.complete_init();
                    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                        "required":["target"],"additionalProperties":false});
                    actor_owned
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
                            Some(schema),
                        )
                        .unwrap();
                    actor_owned
                        .workspace_ops
                        .bind_local_session(
                            &actor_owned.session_id_string(),
                            actor_owned.tool_context.cwd.as_path().to_path_buf(),
                            actor_owned.tool_context.hunk_tracker_handle.clone(),
                            actor_owned.agent.borrow().tool_bridge().toolset(),
                            None,
                        )
                        .unwrap();
                    let actor = Arc::new(actor_owned);
                    let drainer = actor.clone();
                    tasks.push(tokio::task::spawn_local(async move {
                        while let Some(event) = sampler_rx.recv().await {
                            drainer.handle_sampling_event(event).await;
                        }
                    }));

                    let actor_turn = actor.clone();
                    let turn_task = tokio::task::spawn_local(async move {
                        let _ = run_native_history_prompt(
                            &actor_turn,
                            "real jsonl crash before commit",
                            "finding2-real-jsonl-t1",
                        )
                        .await;
                    });
                    // Wait until `record_response_items` is flushed to disk and the primary commit
                    // was intercepted, then tear down the process immediately (hard crash).
                    tokio::time::timeout(std::time::Duration::from_secs(10), crash_rx)
                        .await
                        .expect("Turn 1 must reach primary commit before crash")
                        .unwrap();
                    turn_task.abort();
                    for task in tasks {
                        task.abort();
                    }
                    drop(persistence);
                }

                // Verify on-disk preconditions: Pending primary + uncommitted Discovery & dangling
                // client tool_use in `chat_history.jsonl`, then rewrite `chat_history.jsonl` with
                // non-canonical JSONL whitespace to prove `LoadedHistoryPin` + `load_disk_baseline`
                // byte-CAS works on real disk.
                let chat_file = directory.path().join("chat_history.jsonl");
                let raw_canonical = std::fs::read_to_string(&chat_file).unwrap();
                let non_canonical: String = raw_canonical
                    .lines()
                    .map(|line| format!("  {line}\n"))
                    .collect();
                assert_ne!(raw_canonical, non_canonical);
                std::fs::write(&chat_file, non_canonical.as_bytes()).unwrap();

                let adapter =
                    crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                        directory.path().to_path_buf(),
                    );
                let loaded = adapter.load_session(&info).await.unwrap();
                let pin = loaded
                    .chat_pin
                    .as_ref()
                    .expect("newline-terminated non-canonical chat file must produce LoadedHistoryPin");
                let canonical =
                    xai_chat_state::persistence::native::canonical_before(&loaded.chat_history)
                        .unwrap();
                assert_ne!(
                    pin.raw_digest(),
                    canonical.raw_digest,
                    "precondition: non-canonical chat_history.jsonl must differ from canonical_before"
                );
                assert!(
                    loaded
                        .chat_history
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                    "precondition: crashed disk must contain uncommitted Discovery"
                );
                assert!(
                    loaded.chat_history.iter().any(|item| matches!(
                        item,
                        ConversationItem::Assistant(a)
                            if a.tool_calls.iter().any(|tc| tc.id.as_ref() == CATALOG_CALL_ID)
                    )),
                    "precondition: crashed disk must contain uncommitted dangling tool_use"
                );
                let pre_restart_native = adapter.read_native_history(&info).await.unwrap();
                let pre_cp = pre_restart_native
                    .checkpoint
                    .expect("crashed disk must contain native checkpoint");
                assert!(
                    pre_cp.ledger.transitions.iter().any(|t| {
                        t.get("primary_resolution").and_then(|v| v.as_str()) == Some("Pending")
                    }),
                    "precondition: crashed disk must hold Pending primary (window a)"
                );

                // Phase 2: restart against the same on-disk session directory with the real
                // `LoadedHistoryPin`, run the `spawn_session_actor` post-bootstrap conversation
                // sync + `install_spawned_conversation`, and verify Turn 2 Selected succeeds.
                let persistence2 = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::Wake,
                )
                .await
                .unwrap();

                let mut tasks2 = Vec::new();
                let (gateway_tx2, mut gateway_rx2) = tokio::sync::mpsc::unbounded_channel();
                tasks2.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx2.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));
                let (mut actor_owned2, _) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx2,
                    persistence2.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        persistence2.tx.clone(),
                    )),
                )
                .await;
                let mut sampling2 = actor_owned2
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling2.base_url = server.url();
                sampling2.model = "test".into();
                sampling2.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                sampling2.max_completion_tokens = Some(4096);
                sampling2.max_retries = Some(0);
                sampling2.supports_search_tool = true;
                let (event_tx2, _event_rx2) = tokio::sync::mpsc::unbounded_channel();
                let cancel2 = tokio_util::sync::CancellationToken::new();
                let restarted_handle = xai_chat_state::ChatStateActor::spawn(
                    loaded.chat_history.clone(),
                    sampling2,
                    Box::new(
                        crate::session::chat_persistence::ChannelChatPersistence::new(
                            persistence2.tx.clone(),
                        )
                        .with_loaded_history_pin(loaded.chat_pin),
                    ),
                    event_tx2,
                    cancel2.clone(),
                );
                // Exercise the real `spawn_session_actor` seam: without
                // `sync_spawned_conversation_after_bootstrap`, `install_spawned_conversation`
                // would re-inject `loaded.chat_history` (the rolled-back uncommitted slice!).
                let mut spawned_conv = loaded.chat_history;
                super::spawn::sync_spawned_conversation_after_bootstrap(
                    &restarted_handle,
                    &mut spawned_conv,
                )
                .await;
                assert!(
                    !spawned_conv
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                    "post-bootstrap conversation sync must observe rolled-back history without Discovery: {spawned_conv:?}"
                );
                super::spawn::install_spawned_conversation(&restarted_handle, spawned_conv);

                actor_owned2.chat_state_handle = restarted_handle;
                let mut credentials2 = actor_owned2.chat_state_handle.get_credentials().await;
                credentials2.api_key = Some("test-key".into());
                actor_owned2.chat_state_handle.update_credentials(credentials2);
                actor_owned2.session_info = info.clone();
                actor_owned2.max_retries = 0;
                actor_owned2.transient_retry_enabled = false;
                actor_owned2.memory.flush_config.enabled = false;
                actor_owned2.memory.dream_config.enabled = false;
                actor_owned2.memory.save_on_end = false;
                let (manager2, _models2) = manager_with_entries();
                let mut entry2 = super::support::entry_with_search_flag("test", true);
                entry2.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry2.api_base_url = Some(server.url());
                entry2.api_key = Some("test-key".into());
                manager2.insert_test_entry("test", entry2);
                manager2.set_current_model_id(acp::ModelId::new("test"));
                actor_owned2.models_manager = manager2;
                let (sampler_tx2, mut sampler_rx2) = tokio::sync::mpsc::unbounded_channel();
                actor_owned2.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx2,
                );
                actor_owned2.attach_non_interactive.set(true);
                actor_owned2.mcp_state.lock().await.finish_init();
                actor_owned2.mcp_state.lock().await.complete_init();
                let executions2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema2 = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned2
                    .agent
                    .borrow()
                    .tool_bridge()
                    .register_mcp_tools(
                        "catalog__lookup".into(),
                        U5aClientTool {
                            name: "catalog__lookup",
                            kind: xai_grok_tools::types::tool::ToolKind::Other,
                            executions: executions2.clone(),
                        },
                        Some(schema2),
                    )
                    .unwrap();
                actor_owned2
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned2.session_id_string(),
                        actor_owned2.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned2.tool_context.hunk_tracker_handle.clone(),
                        actor_owned2.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor2 = Arc::new(actor_owned2);
                let drainer2 = actor2.clone();
                tasks2.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx2.recv().await {
                        drainer2.handle_sampling_event(event).await;
                    }
                }));

                // Turn 2 Selected must succeed with NO InvalidHistory and NO leaked call id.
                let turn2 = run_native_history_prompt(
                    &actor2,
                    "turn 2 after real jsonl crash restart",
                    "finding2-real-jsonl-t2",
                )
                .await;
                assert!(
                    turn2.is_ok(),
                    "first Selected turn after real JsonlStorageAdapter restart must succeed: code={} msg={}",
                    catalog_error_field(&turn2, "code"),
                    catalog_error_field(&turn2, "message")
                );
                let requests: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|r| r.path == "/v1/messages")
                    .collect();
                assert_eq!(requests.len(), 2, "expected Turn 1 + Turn 2 wire requests");
                let t2_body = serde_json::to_string(&requests[1].body).unwrap();
                assert!(
                    !t2_body.contains(CATALOG_CALL_ID),
                    "Turn 2 wire body must NOT contain rolled-back call id `{CATALOG_CALL_ID}`: {t2_body}"
                );
                assert!(
                    !t2_body.contains("tool_search_tool_result"),
                    "Turn 2 wire body must NOT contain unlinked Turn 1 Discovery: {t2_body}"
                );

                // Flush and verify on-disk history + compaction on the real JsonlStorageAdapter.
                let conv_after = actor2.chat_state_handle.get_conversation().await;
                assert!(
                    !conv_after
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                    "no unlinked Turn 1 Discovery may remain in memory: {conv_after:?}"
                );
                let snapshot = xai_chat_state::CompactionSnapshot::of(&conv_after);
                assert_eq!(
                    actor2
                        .chat_state_handle
                        .install_compaction(
                            vec![ConversationItem::user("[compacted after real jsonl restart]")],
                            snapshot,
                        )
                        .await,
                    xai_chat_state::CompactionInstall::Installed,
                    "compaction must succeed on the restarted real JsonlStorageAdapter session"
                );
                let (ftx, frx) = tokio::sync::oneshot::channel();
                persistence2
                    .tx
                    .send(PersistenceMsg::FlushAndAck { respond_to: ftx })
                    .unwrap();
                frx.await.unwrap().unwrap();
                let final_loaded = adapter.load_session(&info).await.unwrap();
                assert!(
                    !final_loaded
                        .chat_history
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                    "final on-disk chat_history.jsonl must have zero unlinked Discovery items"
                );

                cancel2.cancel();
                for task in tasks2 {
                    task.abort();
                }
                drop(persistence2);
            });
        });
    });
}

fn gap_summary_sse(text: &str) -> xai_grok_test_support::ScriptedResponse {
    super::length_salvage_tests::messages_stop_sse(text)
}

fn gap_catalog_response(tag: &str) -> Vec<Value> {
    let msg_id = format!("msg_gap_{tag}");
    let srv_id = format!("srvtoolu_gap_{tag}");
    let call_id = format!("call_gap_{tag}");
    vec![
        json!({"type":"message_start","message":{
            "id":msg_id,"type":"message","role":"assistant","model":"test",
            "content":[],"stop_reason":null,"usage":{"input_tokens":9,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"server_tool_use","id":srv_id,
            "name":"tool_search_tool_bm25","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{
            "type":"input_json_delta","partial_json":"{\"query\":\"catalog lookup\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"tool_search_tool_result","tool_use_id":srv_id,
            "content":{"type":"tool_search_tool_search_result","tool_references":[
                {"type":"tool_reference","tool_name":"catalog__lookup"}]}}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{
            "type":"tool_use","id":call_id,"name":"catalog__lookup","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{
            "type":"input_json_delta","partial_json":"{\"target\":\"row\"}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
            "usage":{"input_tokens":9,"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ]
}

fn gap_session_unified_entries(session_id: &str) -> Vec<serde_json::Value> {
    let Some(raw) = xai_grok_telemetry::unified_log::snapshot_session_log(session_id) else {
        return Vec::new();
    };
    String::from_utf8(raw)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect()
}

fn gap_assert_unified_hygiene(
    entries: &[serde_json::Value],
    dir_path: &std::path::Path,
    sentinels: &[&str],
) {
    let dir_str = dir_path.to_string_lossy();
    let home = std::env::var("HOME").unwrap_or_default();
    for entry in entries {
        let ctx_str = entry["ctx"].to_string();
        assert!(
            !ctx_str.contains('/'),
            "unified.jsonl ctx must not contain file paths: {entry}"
        );
        if !dir_str.is_empty() {
            assert!(
                !ctx_str.contains(dir_str.as_ref()),
                "unified.jsonl ctx must not contain session dir path: {entry}"
            );
        }
        if !home.is_empty() {
            assert!(
                !ctx_str.contains(&home),
                "unified.jsonl ctx must not contain home path: {entry}"
            );
        }
        assert!(
            !ctx_str.contains('@'),
            "unified.jsonl ctx must not contain emails: {entry}"
        );
        for sentinel in sentinels {
            assert!(
                !ctx_str.contains(sentinel),
                "unified.jsonl ctx must not leak prompt/secret sentinel `{sentinel}`: {entry}"
            );
        }
    }
}

/// Gap 1 end-to-end shell test on a real `JsonlStorageAdapter` on-disk session:
/// Drives real `CompactionInstall::NotAcked` (`CommitRefused` and `DiskAuthorityMismatch`),
/// real `context_budget_exceeded`, real `native_history_read_refused` paths
/// (`primary_capture_status`, `tool_calls_handoff`, and `primary_commit_not_committed`),
/// and real actor-side `ChatStateEvent::NativeHistoryRefused` (`register_owner` -> `lineage_mismatch`)
/// through `run_session` into `unified.jsonl`, asserting every record names its specific
/// site/branch/reason and passes strict hygiene (no paths, content, emails, or secrets).
#[test]
fn finding2_gap1_unified_log_records_specific_compaction_and_native_refusals() {
    const SECRET_SENTINEL: &str = "GAP1_SECRET_PROMPT_SENTINEL_9942";

    xai_grok_telemetry::unified_log::redirect_to_temp_for_tests();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                // Turn 1: establishes a real on-disk native compound checkpoint (gen >= 1).
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("gap1 turn 1 ok"),
                );

                let directory = tempfile::tempdir().unwrap();
                let session_id = format!("gap1-unified-{}", uuid::Uuid::new_v4());
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(session_id.clone()),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                let fail_rewrites = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let fail_next_capture = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let fail_next_primary = Arc::new(std::sync::atomic::AtomicBool::new(false));

                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let fail_rewrites_p = fail_rewrites.clone();
                let fail_capture_p = fail_next_capture.clone();
                let fail_primary_p = fail_next_primary.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeRewriteAndAck { respond_to, .. }
                                if fail_rewrites_p.load(std::sync::atomic::Ordering::SeqCst) =>
                            {
                                let _ = respond_to.send(Err(
                                    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::StaleHistory,
                                ));
                            }
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending,
                                respond_to,
                            } => {
                                if !write.transaction.starts_with("primary:")
                                    && fail_capture_p.swap(false, std::sync::atomic::Ordering::SeqCst)
                                {
                                    let _ = respond_to.send(Err(
                                        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
                                    ));
                                } else if write.transaction.starts_with("primary:")
                                    && fail_primary_p.swap(false, std::sync::atomic::Ordering::SeqCst)
                                {
                                    let _ = respond_to.send(Err(
                                        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
                                    ));
                                } else {
                                    let _ = real_tx.send(
                                        PersistenceMsg::PersistNativeCheckpointAndAck {
                                            write,
                                            pending,
                                            respond_to,
                                        },
                                    );
                                }
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));

                let (mut actor_owned, session_event_rx) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx.clone(),
                    )),
                )
                .await;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampler::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                let (chat_event_tx, chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
                let cancel_token = tokio_util::sync::CancellationToken::new();
                actor_owned.chat_state_handle = xai_chat_state::ChatStateActor::spawn(
                    Vec::new(),
                    sampling,
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                    chat_event_tx,
                    cancel_token.clone(),
                );
                let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                credentials.api_key = Some("test-key".into());
                actor_owned.chat_state_handle.update_credentials(credentials);
                actor_owned.session_info = info.clone();
                actor_owned.max_retries = 0;
                actor_owned.transient_retry_enabled = false;
                actor_owned.memory.flush_config.enabled = false;
                actor_owned.memory.dream_config.enabled = false;
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(super::run_session(
                    actor.clone(),
                    cmd_rx,
                    chat_event_rx,
                    session_event_rx,
                    None,
                    Arc::new(parking_lot::Mutex::new(
                        xai_grok_workspace::file_system::CodebaseIndexManager::new(),
                    )),
                    std::path::PathBuf::from("/tmp"),
                    crate::session::fs_watch::FsWatchCapabilities::none(),
                )));
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Seed a system message into memory and chat_history.jsonl so compaction can summarize.
                actor
                    .chat_state_handle
                    .push_user_messages_batch_and_ack(vec![ConversationItem::system(
                        "You are a test assistant.",
                    )])
                    .await
                    .unwrap();

                // Turn 1: establishes compound checkpoint on disk.
                let turn1 = run_native_history_prompt(
                    &actor,
                    "turn 1 GAP1_SECRET_PROMPT_SENTINEL_9942",
                    "gap1-turn-1",
                )
                .await;
                assert!(
                    turn1.is_ok(),
                    "Turn 1 must succeed: code={} msg={}",
                    catalog_error_field(&turn1, "code"),
                    catalog_error_field(&turn1, "message")
                );

                // 1. Real CompactionInstall::NotAcked(CommitRefused)
                fail_rewrites.store(true, std::sync::atomic::Ordering::SeqCst);
                server.enqueue_response("/v1/messages", gap_summary_sse("summary commit refused"));
                let err_commit_refused = actor
                    .run_compact_only(
                        super::compaction::AutoCompactTriggerInfo {
                            tokens_used: 100,
                            context_window: 256_000,
                            percentage: 90,
                            reason_override: None,
                        },
                        false,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&err_commit_refused),
                    Some("compaction_not_committed")
                );
                assert!(
                    crate::sampling::error::acp_error_message(&err_commit_refused)
                        .contains("commit_refused"),
                    "error message must name commit_refused: {err_commit_refused:?}"
                );
                fail_rewrites.store(false, std::sync::atomic::Ordering::SeqCst);

                // 2. Real CompactionInstall::NotAcked(DiskAuthorityMismatch)
                assert!(
                    actor
                        .chat_state_handle
                        .diverge_native_checkpoint_from_disk()
                        .await
                );
                server.enqueue_response("/v1/messages", gap_summary_sse("summary disk mismatch"));
                let err_mismatch = actor
                    .run_compact_only(
                        super::compaction::AutoCompactTriggerInfo {
                            tokens_used: 100,
                            context_window: 256_000,
                            percentage: 90,
                            reason_override: None,
                        },
                        false,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&err_mismatch),
                    Some("compaction_not_committed")
                );
                assert!(
                    crate::sampling::error::acp_error_message(&err_mismatch)
                        .contains("disk_authority_mismatch")
                );
                // Re-sync checkpoint back to disk before continuing.
                assert!(
                    actor
                        .chat_state_handle
                        .reload_native_history_from_disk()
                        .await
                        .unwrap()
                );

                // 3. Real context_budget_exceeded -> shell.compaction.budget_refused
                let mut tight = actor.chat_state_handle.get_sampling_config().await.unwrap();
                let saved_window = tight.context_window;
                tight.context_window = std::num::NonZeroU64::new(1).unwrap();
                actor.chat_state_handle.update_sampling_config(tight.clone());
                let _ = actor.chat_state_handle.get_sampling_config().await;
                let err_budget = actor.budget_gate_before_sample(false).await.unwrap_err();
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&err_budget),
                    Some("context_budget_exceeded")
                );
                tight.context_window = saved_window;
                actor.chat_state_handle.update_sampling_config(tight);
                let _ = actor.chat_state_handle.get_sampling_config().await;

                // 4. Actor-side refusal routed via ChatStateEvent::NativeHistoryRefused -> run_session
                let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
                let target_domain = super::switch_projection::production_native_replay_domain(
                    &actor.chat_state_handle.get_sampling_config().await.unwrap(),
                )
                .unwrap();
                let _ = actor
                    .chat_state_handle
                    .register_native_history_owner(
                        "wrong-lineage".into(),
                        "gap1-bad-lineage".into(),
                        target_domain,
                        xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner::OwningPrimary,
                        active,
                    )
                    .await
                    .unwrap_err();

                // 5. Real native_history_read_refused path (a): primary_commit_not_committed
                fail_next_primary.store(true, std::sync::atomic::Ordering::SeqCst);
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(gap_catalog_response("turn2")),
                );
                let err_primary = run_native_history_prompt(
                    &actor,
                    "turn 2 fail primary GAP1_SECRET_PROMPT_SENTINEL_9942",
                    "gap1-turn-2-primary",
                )
                .await
                .err()
                .expect("Turn 2 must fail when primary commit errors");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&err_primary),
                    Some("native_history_read_refused")
                );

                // 6. Real native_history_read_refused path (b): tool_calls_handoff (Persistence latched)
                let err_handoff = actor
                    .execute_tool_calls_with_native_recovery(Vec::new(), Some("test".into()), None)
                    .await
                    .err()
                    .expect("tool_calls handoff must fail while Persistence is latched");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&err_handoff),
                    Some("native_history_read_refused")
                );

                // Recover via manual /compact so we can also hit path (c): primary_capture_status!
                server.enqueue_response("/v1/messages", gap_summary_sse("summary recover for capture"));
                actor
                    .run_compact()
                    .await
                    .expect("manual /compact must recover before capture-status refusal leg");

                // 7. Real native_history_read_refused path (c): primary_capture_status
                fail_next_capture.store(true, std::sync::atomic::Ordering::SeqCst);
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(gap_catalog_response("turn3")),
                );
                let err_capture = run_native_history_prompt(
                    &actor,
                    "turn 3 fail capture GAP1_SECRET_PROMPT_SENTINEL_9942",
                    "gap1-turn-3-capture",
                )
                .await
                .err()
                .expect("Turn 3 must fail when capture fails");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&err_capture),
                    Some("native_history_read_refused")
                );

                // 8. Shell-side `register_owner` refusal while `Persistence` is latched:
                // emits `shell.native_history.refused` at site="register_owner".
                let err_owner = run_native_history_prompt(
                    &actor,
                    "turn 4 owner refused GAP1_SECRET_PROMPT_SENTINEL_9942",
                    "gap1-turn-4-owner",
                )
                .await
                .err()
                .expect("Turn 4 must fail at register_owner while Persistence is latched");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&err_owner),
                    Some("native_history_owner_refused")
                );

                // 9. Recover via manual /compact, buffer an unadmitted attempt so
                // `native_source_unretained() == true`, and hit shell-side `compaction_pre_loss`.
                server.enqueue_response(
                    "/v1/messages",
                    gap_summary_sse("summary recover for pre_loss"),
                );
                actor
                    .run_compact()
                    .await
                    .expect("manual /compact must recover before pre_loss leg");
                let pre_loss_lease = actor
                    .chat_state_handle
                    .begin_native_primary_capture(
                        session_id.clone(),
                        "gap1-pre-loss-req".into(),
                        9,
                        None,
                    )
                    .await
                    .expect("begin capture for pre_loss leg");
                let unadmitted_attempt = std::sync::Arc::new(
                    xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence {
                        attempt: 1,
                        admitted: false,
                        response_started: true,
                        provider_response_id: Some(serde_json::json!("msg_gap1_pre_loss")),
                        source_stop_reason: Some("end_turn".into()),
                        stream_complete: true,
                        status: xai_grok_sampling_types::conversation::native_search_history::NativeResponseStatus::Accepted,
                        blocks: vec![
                            xai_grok_sampling_types::conversation::native_search_history::NativeCapturedBlock {
                                wire_index: 0,
                                arrival_ordinal: 0,
                                raw: serde_json::json!({"type": "text", "text": "buffered"}).to_string(),
                                partial_json: None,
                                state: xai_grok_sampling_types::conversation::native_search_history::NativeBlockState::ClosedFaithful,
                            },
                        ],
                        usage: std::collections::BTreeMap::new(),
                        messages_metadata: xai_grok_sampling_types::conversation::native_search_history::NativeMessagesCapture::CompatibilityUnrecorded,
                        latency_ms: Some(1),
                        http_dispatches: 1,
                        observed_bytes: 64,
                        failed_block: None,
                        view_roles: Vec::new(),
                        view_digests: Vec::new(),
                    },
                );
                actor
                    .chat_state_handle
                    .append_native_evidence(
                        "gap1-pre-loss-req".into(),
                        pre_loss_lease.clone(),
                        xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(
                            unadmitted_attempt,
                        ),
                    )
                    .await
                    .expect("buffer unadmitted attempt");
                let err_pre_loss = actor
                    .run_compact()
                    .await
                    .expect_err("manual /compact on Selected must refuse while native source is unretained");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&err_pre_loss),
                    Some("native_history_pre_loss_compaction")
                );
                actor
                    .chat_state_handle
                    .append_native_evidence(
                        "gap1-pre-loss-req".into(),
                        pre_loss_lease,
                        xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::End,
                    )
                    .await
                    .expect("finish pre_loss lease");

                // Allow run_session to drain queued ChatStateEvents into unified.jsonl.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;

                let entries = gap_session_unified_entries(&session_id);
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.compaction.not_acked"
                            && e["ctx"]["reason"] == "commit_refused"
                            && e["ctx"]["unavailable"] == "StaleHistory"
                            && e["ctx"]["compound_route"] == true
                    }),
                    "missing CommitRefused unified.jsonl entry: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.compaction.not_acked"
                            && e["ctx"]["reason"] == "disk_authority_mismatch"
                            && e["ctx"]["memory_generation"].is_u64()
                            && e["ctx"]["disk_generation"].is_u64()
                    }),
                    "missing DiskAuthorityMismatch unified.jsonl entry: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.compaction.budget_refused"
                            && e["ctx"]["code"] == "context_budget_exceeded"
                    }),
                    "missing budget_refused unified.jsonl entry: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.read_refused"
                            && e["ctx"]["site"] == "primary_commit_not_committed"
                            && e["ctx"]["reason"] == "Persistence"
                    }) || entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.read_refused"
                            && e["ctx"]["site"] == "primary_commit_settle_failed"
                            && e["ctx"]["reason"] == "Persistence"
                    }),
                    "missing primary_commit unified.jsonl entry: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.read_refused"
                            && e["ctx"]["site"] == "tool_calls_handoff"
                            && e["ctx"]["branch"] == "read_native_history"
                            && e["ctx"]["reason"] == "Persistence"
                    }),
                    "missing tool_calls_handoff unified.jsonl entry: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.read_refused"
                            && e["ctx"]["site"] == "primary_capture_status"
                            && e["ctx"]["branch"] == "native_primary_capture_status"
                            && e["ctx"]["reason"] == "Persistence"
                    }),
                    "missing primary_capture_status unified.jsonl entry: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.refused"
                            && e["ctx"]["site"] == "register_owner"
                            && e["ctx"]["branch"] == "lineage_mismatch"
                            && e["ctx"]["reason"] == "StaleHistory"
                    }),
                    "missing actor-side register_owner refusal in unified.jsonl: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.refused"
                            && e["ctx"]["site"] == "register_owner"
                            && e["ctx"]["branch"] == "native_history_owner_refused"
                            && e["ctx"]["reason"] == "Persistence"
                    }),
                    "missing shell-side register_owner refusal with {{site, branch, reason}} shape: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.refused"
                            && e["ctx"]["site"] == "compaction_pre_loss"
                            && e["ctx"]["branch"] == "manual"
                            && e["ctx"]["reason"] == "native_history_pre_loss_compaction"
                    }),
                    "missing shell-side compaction_pre_loss refusal with {{site, branch, reason}} shape: {entries:?}"
                );
                let refused_entries: Vec<&serde_json::Value> = entries
                    .iter()
                    .filter(|e| e["msg"] == "shell.native_history.refused")
                    .collect();
                assert!(
                    !refused_entries.is_empty(),
                    "expected at least one shell.native_history.refused record"
                );
                for entry in &refused_entries {
                    let obj = entry["ctx"]
                        .as_object()
                        .unwrap_or_else(|| panic!("refused ctx must be a JSON object: {entry}"));
                    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
                    keys.sort_unstable();
                    assert_eq!(
                        keys,
                        vec!["branch", "reason", "site"],
                        "every shell.native_history.refused record must have exact {{site, branch, reason}} shape: {entry}"
                    );
                    assert!(
                        obj["site"].as_str().is_some_and(|s| !s.is_empty()),
                        "refused site must be a non-empty string: {entry}"
                    );
                    assert!(
                        obj["branch"].as_str().is_some_and(|s| !s.is_empty()),
                        "refused branch must be a non-empty string: {entry}"
                    );
                    assert!(
                        obj["reason"].is_null()
                            || obj["reason"].as_str().is_some_and(|s| !s.is_empty()),
                        "refused reason must be null or a non-empty string: {entry}"
                    );
                }
                gap_assert_unified_hygiene(&entries, directory.path(), &[SECRET_SENTINEL]);

                cancel_token.cancel();
                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Gap 2A end-to-end shell test on a real `JsonlStorageAdapter` session:
/// Reproduces the exact production wedge (a `primary_write` stalls past the actor's real 5 s
/// timeout and then lands late on disk, leaving memory one generation behind disk with
/// `Indeterminate` + `reload_after_reject`), then confirms the next compaction recovers in the
/// SAME process without `/new` and without restart, and the next `Selected` turn plans cleanly.
#[test]
fn finding2_gap2_late_primary_write_wedge_recovers_on_compaction_and_next_turn_plans() {
    xai_grok_telemetry::unified_log::redirect_to_temp_for_tests();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                // Turn 1: triggers primary_write timeout that lands late on real JsonlStorageAdapter.
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("turn 1 continuation if reached"),
                );

                let directory = tempfile::tempdir().unwrap();
                let session_id = format!("gap2-late-primary-{}", uuid::Uuid::new_v4());
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(session_id.clone()),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                let delay_next_primary = Arc::new(std::sync::atomic::AtomicBool::new(true));
                let late_primary_landed = Arc::new(tokio::sync::Notify::new());
                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let delay_primary_p = delay_next_primary.clone();
                let late_landed_p = late_primary_landed.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending,
                                respond_to,
                            } if write.transaction.starts_with("primary:")
                                && delay_primary_p
                                    .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                // Stall past the actor's real 5 s `primary_write` timeout, then
                                // let the real JsonlStorageAdapter write land on disk so disk is
                                // a generation ahead of memory.
                                tokio::time::sleep(std::time::Duration::from_millis(5300)).await;
                                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                                real_tx
                                    .send(PersistenceMsg::PersistNativeCheckpointAndAck {
                                        write,
                                        pending,
                                        respond_to: ack_tx,
                                    })
                                    .unwrap();
                                let res = ack_rx.await.unwrap();
                                assert!(res.is_ok(), "late primary_write must land on disk: {res:?}");
                                late_landed_p.notify_waiters();
                                let _ = respond_to.send(res);
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));

                let (mut actor_owned, session_event_rx) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx.clone(),
                    )),
                )
                .await;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampler::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                let (chat_event_tx, chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
                let cancel_token = tokio_util::sync::CancellationToken::new();
                actor_owned.chat_state_handle = xai_chat_state::ChatStateActor::spawn(
                    Vec::new(),
                    sampling,
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                    chat_event_tx,
                    cancel_token.clone(),
                );
                let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                credentials.api_key = Some("test-key".into());
                actor_owned.chat_state_handle.update_credentials(credentials);
                actor_owned.session_info = info.clone();
                actor_owned.max_retries = 0;
                actor_owned.transient_retry_enabled = false;
                actor_owned.memory.flush_config.enabled = false;
                actor_owned.memory.dream_config.enabled = false;
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(super::run_session(
                    actor.clone(),
                    cmd_rx,
                    chat_event_rx,
                    session_event_rx,
                    None,
                    Arc::new(parking_lot::Mutex::new(
                        xai_grok_workspace::file_system::CodebaseIndexManager::new(),
                    )),
                    std::path::PathBuf::from("/tmp"),
                    crate::session::fs_watch::FsWatchCapabilities::none(),
                )));
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Seed a system message into memory and chat_history.jsonl so compaction can summarize.
                actor
                    .chat_state_handle
                    .push_user_messages_batch_and_ack(vec![ConversationItem::system(
                        "You are a test assistant.",
                    )])
                    .await
                    .unwrap();

                // Turn 1: primary_write times out at 5 s and lands late on disk at 5.3 s.
                let turn1 = run_native_history_prompt(
                    &actor,
                    "reproduce late primary_write wedge",
                    "gap2-turn-1",
                )
                .await;
                assert!(
                    turn1.is_ok(),
                    "Turn 1 settles after late primary_write lands via FIFO reload: code={} msg={}",
                    catalog_error_field(&turn1, "code"),
                    catalog_error_field(&turn1, "message")
                );
                // Confirm the real 5 s primary_write timeout fired and reached unified.jsonl.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let entries = gap_session_unified_entries(&session_id);
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.timeout"
                            && e["ctx"]["site"] == "primary_write"
                    }),
                    "must have hit real 5 s primary_write timeout: {entries:?}"
                );

                // Verify disk generation on real JsonlStorageAdapter before compaction.
                use crate::session::storage::StorageAdapter;
                let adapter =
                    crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                        directory.path().to_path_buf(),
                    );
                let disk_before_compact = adapter
                    .read_native_history(&info)
                    .await
                    .unwrap()
                    .checkpoint
                    .expect("checkpoint must be on disk after late primary_write");
                let gen_before_compact = disk_before_compact.record.generation;

                // Next compaction in the SAME process (no /new, no restart) must commit cleanly!
                server.enqueue_response(
                    "/v1/messages",
                    gap_summary_sse("compacted after late primary_write recovery"),
                );
                actor
                    .run_compact_only(
                        super::compaction::AutoCompactTriggerInfo {
                            tokens_used: 120,
                            context_window: 256_000,
                            percentage: 90,
                            reason_override: None,
                        },
                        false,
                    )
                    .await
                    .expect("compaction must recover in-process without /new or restart");

                let disk_after_compact = adapter
                    .read_native_history(&info)
                    .await
                    .unwrap()
                    .checkpoint
                    .expect("compacted checkpoint must exist on disk");
                assert!(
                    disk_after_compact.record.generation > gen_before_compact,
                    "compaction must advance disk generation ({} -> {})",
                    gen_before_compact,
                    disk_after_compact.record.generation
                );
                assert!(
                    actor.chat_state_handle.read_native_history().await.is_ok(),
                    "native history must be healthy after in-process recovery + compaction"
                );

                // Next Selected turn in the SAME process must plan and succeed!
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("turn 2 after recovery ok"),
                );
                let turn2 = run_native_history_prompt(
                    &actor,
                    "turn 2 after late primary_write recovery and compaction",
                    "gap2-turn-2",
                )
                .await;
                assert!(
                    turn2.is_ok(),
                    "next Selected turn must plan and succeed in same process: code={} msg={}",
                    catalog_error_field(&turn2, "code"),
                    catalog_error_field(&turn2, "message")
                );

                cancel_token.cancel();
                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Gap 2B end-to-end shell test on a real `JsonlStorageAdapter` session:
/// Reproduces a known-bad wedge (`Persistence`, non-clearable per C6), confirms:
/// 1. Automatic reload does NOT clear the known-bad latch (C6 preserved);
/// 2. The user gets an actionable error naming the reason and `/compact` (no `/new` needed);
/// 3. Explicit manual `/compact` (even with `DiskAuthorityMismatch`) reloads, commits a fresh
///    validated checkpoint to disk, verifies disk via FIFO read, clears the known-bad latch,
///    emits `shell.native_history.recovered`, and lets the very next `Selected` turn plan cleanly!
#[test]
fn finding2_gap2_known_bad_wedge_actionable_error_and_manual_compact_recovery_without_new() {
    xai_grok_telemetry::unified_log::redirect_to_temp_for_tests();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("gap2b turn 1 ok"),
                );

                let directory = tempfile::tempdir().unwrap();
                let session_id = format!("gap2b-known-bad-{}", uuid::Uuid::new_v4());
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(session_id.clone()),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                let fail_next_capture = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let fail_rewrites = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let fail_capture_p = fail_next_capture.clone();
                let fail_rewrites_p = fail_rewrites.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                pending,
                                respond_to,
                            } if !write.transaction.starts_with("primary:")
                                && fail_capture_p
                                    .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                let _ = respond_to.send(Err(
                                    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
                                ));
                            }
                            PersistenceMsg::PersistNativeRewriteAndAck { respond_to, .. }
                                if fail_rewrites_p.load(std::sync::atomic::Ordering::SeqCst) =>
                            {
                                let _ = respond_to.send(Err(
                                    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::StaleHistory,
                                ));
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));

                let (mut actor_owned, session_event_rx) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx.clone(),
                    )),
                )
                .await;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampler::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                let (chat_event_tx, chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
                let cancel_token = tokio_util::sync::CancellationToken::new();
                actor_owned.chat_state_handle = xai_chat_state::ChatStateActor::spawn(
                    Vec::new(),
                    sampling,
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                    chat_event_tx,
                    cancel_token.clone(),
                );
                let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                credentials.api_key = Some("test-key".into());
                actor_owned.chat_state_handle.update_credentials(credentials);
                actor_owned.session_info = info.clone();
                actor_owned.max_retries = 0;
                actor_owned.transient_retry_enabled = false;
                actor_owned.memory.flush_config.enabled = false;
                actor_owned.memory.dream_config.enabled = false;
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(super::run_session(
                    actor.clone(),
                    cmd_rx,
                    chat_event_rx,
                    session_event_rx,
                    None,
                    Arc::new(parking_lot::Mutex::new(
                        xai_grok_workspace::file_system::CodebaseIndexManager::new(),
                    )),
                    std::path::PathBuf::from("/tmp"),
                    crate::session::fs_watch::FsWatchCapabilities::none(),
                )));
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Seed a system message into memory and chat_history.jsonl so compaction can summarize.
                actor
                    .chat_state_handle
                    .push_user_messages_batch_and_ack(vec![ConversationItem::system(
                        "You are a test assistant.",
                    )])
                    .await
                    .unwrap();

                // Turn 1 succeeds and establishes real on-disk checkpoint.
                assert!(
                    run_native_history_prompt(&actor, "gap2b turn 1", "gap2b-t1")
                        .await
                        .is_ok()
                );

                // Inject a known-bad wedge (`Persistence`, non-clearable per C6) during Turn 2.
                fail_next_capture.store(true, std::sync::atomic::Ordering::SeqCst);
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                let turn2_err =
                    run_native_history_prompt(&actor, "gap2b turn 2 known-bad", "gap2b-t2")
                        .await
                        .err()
                        .expect("Turn 2 must fail under known-bad Persistence");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&turn2_err),
                    Some("native_history_read_refused")
                );
                let turn2_msg = crate::sampling::error::acp_error_message(&turn2_err);
                assert!(
                    turn2_msg.contains("Persistence") && turn2_msg.contains("/compact"),
                    "known-bad refusal must give actionable /compact guidance: {turn2_msg}"
                );

                // Automatic reload (triggered by next command) must NOT clear known-bad (C6!).
                let _ = actor.chat_state_handle.get_conversation().await;
                assert_eq!(
                    actor.chat_state_handle.read_native_history().await.err(),
                    Some(
                        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence
                    ),
                    "C6: automatic reload must NOT clear known-bad Persistence latch"
                );

                // While storage still refuses rewrites, auto-compact fails with actionable error.
                fail_rewrites.store(true, std::sync::atomic::Ordering::SeqCst);
                server.enqueue_response("/v1/messages", gap_summary_sse("blocked compact"));
                let auto_err = actor
                    .run_compact_only(
                        super::compaction::AutoCompactTriggerInfo {
                            tokens_used: 120,
                            context_window: 256_000,
                            percentage: 90,
                            reason_override: None,
                        },
                        false,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&auto_err),
                    Some("compaction_not_committed")
                );
                let auto_msg = crate::sampling::error::acp_error_message(&auto_err);
                assert!(
                    auto_msg.contains("commit_refused") && auto_msg.contains("/compact"),
                    "compaction_not_committed must name refusal branch and /compact: {auto_msg}"
                );
                fail_rewrites.store(false, std::sync::atomic::Ordering::SeqCst);

                // Also diverge memory checkpoint from disk to verify manual /compact's reload+retry!
                assert!(
                    actor
                        .chat_state_handle
                        .diverge_native_checkpoint_from_disk()
                        .await
                );

                // User runs explicit manual `/compact` in the SAME session (no /new, no restart).
                server.enqueue_response(
                    "/v1/messages",
                    gap_summary_sse("manual compact recovery summary"),
                );
                actor
                    .run_compact()
                    .await
                    .expect("explicit manual /compact must reload, commit, and recover known-bad wedge");

                assert!(
                    actor.chat_state_handle.read_native_history().await.is_ok(),
                    "native history must be available after verified manual /compact recovery"
                );

                // Next Selected turn in the SAME session must plan and succeed!
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("turn 3 after manual /compact ok"),
                );
                let turn3 = run_native_history_prompt(
                    &actor,
                    "turn 3 after manual compact recovery",
                    "gap2b-t3",
                )
                .await;
                assert!(
                    turn3.is_ok(),
                    "next Selected turn must succeed after manual /compact recovery: code={} msg={}",
                    catalog_error_field(&turn3, "code"),
                    catalog_error_field(&turn3, "message")
                );

                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let entries = gap_session_unified_entries(&session_id);
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.recovered"
                            && e["ctx"]["trigger"] == "manual_compact"
                            && e["ctx"]["previous_unavailable"] == "Persistence"
                    }),
                    "missing shell.native_history.recovered entry in unified.jsonl: {entries:?}"
                );
                gap_assert_unified_hygiene(&entries, directory.path(), &[]);

                cancel_token.cancel();
                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Goal 3 shell-level end-to-end test on a real `JsonlStorageAdapter` session:
/// Reproduces a crash-restart with an ANSWERED Rejected slice on disk (Pending primary +
/// Discovery + Assistant(tool_use) + real ToolResult), reopens the session directory so boot
/// strips ONLY Discovery, runs real shell `actor.run_compact()` (full shell compaction request
/// planning, caps check, and compound install), and then runs a real Selected turn!
#[test]
fn finding2_answered_slice_strip_shell_compaction_and_selected_turn() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    gap_summary_sse("compacted after answered slice strip"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("selected turn after compact ok"),
                );

                let directory = tempfile::tempdir().unwrap();
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(format!(
                        "finding2-ans-shell-{}",
                        directory.path().file_name().unwrap().to_string_lossy()
                    )),
                    cwd: "/tmp".into(),
                };

                // Phase 1: capture lands Pending on disk, items are pushed, primary commit is
                // intercepted -> hard crash, then real ToolResult lands in chat_history.jsonl.
                {
                    let persistence = crate::session::persistence::new_with_explicit_dir(
                        &info,
                        directory.path().to_path_buf(),
                        acp::ModelId::new("test"),
                        xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                        "test".into(),
                        crate::session::persistence::ExplicitSessionOpen::New {
                            identity: None,
                            next_trace_turn: None,
                        },
                    )
                    .await
                    .unwrap();
                    let (crash_tx, crash_rx) = tokio::sync::oneshot::channel();
                    let crash_tx = Arc::new(std::sync::Mutex::new(Some(crash_tx)));
                    let (proxy_tx, mut proxy_rx) =
                        tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                    let real_tx = persistence.tx.clone();
                    let mut tasks = Vec::new();
                    tasks.push(tokio::task::spawn_local(async move {
                        while let Some(msg) = proxy_rx.recv().await {
                            match msg {
                                PersistenceMsg::PersistNativeCheckpointAndAck {
                                    write,
                                    respond_to,
                                    ..
                                } if write.transaction.starts_with("primary:") => {
                                    let (ftx, frx) = tokio::sync::oneshot::channel();
                                    let _ = real_tx.send(PersistenceMsg::FlushAndAck { respond_to: ftx });
                                    let _ = frx.await;
                                    if let Some(tx) = crash_tx.lock().unwrap().take() {
                                        let _ = tx.send(());
                                    }
                                    drop(respond_to);
                                }
                                other => {
                                    let _ = real_tx.send(other);
                                }
                            }
                        }
                    }));
                    let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                    tasks.push(tokio::task::spawn_local(async move {
                        while let Some(message) = gateway_rx.recv().await {
                            if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                                let _ = args.response_tx.send(Ok(()));
                            }
                        }
                    }));
                    let (mut actor_owned, _) = create_test_actor_with_chat_persistence(
                        0,
                        256_000,
                        85,
                        gateway_tx,
                        persistence.tx.clone(),
                        Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                            proxy_tx,
                        )),
                    )
                    .await;
                    actor_owned.session_info = info.clone();
                    actor_owned.max_retries = 0;
                    actor_owned.transient_retry_enabled = false;
                    actor_owned.memory.flush_config.enabled = false;
                    actor_owned.memory.dream_config.enabled = false;
                    actor_owned.memory.save_on_end = false;
                    let (manager, _models) = manager_with_entries();
                    let mut entry = super::support::entry_with_search_flag("test", true);
                    entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                    entry.api_base_url = Some(server.url());
                    entry.api_key = Some("test-key".into());
                    manager.insert_test_entry("test", entry);
                    manager.set_current_model_id(acp::ModelId::new("test"));
                    actor_owned.models_manager = manager;
                    let mut sampling = actor_owned
                        .chat_state_handle
                        .get_sampling_config()
                        .await
                        .unwrap();
                    sampling.base_url = server.url();
                    sampling.model = "test".into();
                    sampling.api_backend = xai_grok_sampler::ApiBackend::Messages;
                    sampling.max_completion_tokens = Some(4096);
                    sampling.max_retries = Some(0);
                    sampling.supports_search_tool = true;
                    actor_owned.chat_state_handle.update_sampling_config(sampling);
                    let mut credentials = actor_owned.chat_state_handle.get_credentials().await;
                    credentials.api_key = Some("test-key".into());
                    actor_owned.chat_state_handle.update_credentials(credentials);
                    let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                    actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                        config.clone(),
                        xai_grok_sampler::RetryPolicy {
                            max_retries: 0,
                            ..Default::default()
                        },
                        sampler_tx,
                    );
                    actor_owned.attach_non_interactive.set(true);
                    actor_owned.mcp_state.lock().await.finish_init();
                    actor_owned.mcp_state.lock().await.complete_init();
                    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                        "required":["target"],"additionalProperties":false});
                    actor_owned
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
                            Some(schema),
                        )
                        .unwrap();
                    actor_owned
                        .workspace_ops
                        .bind_local_session(
                            &actor_owned.session_id_string(),
                            actor_owned.tool_context.cwd.as_path().to_path_buf(),
                            actor_owned.tool_context.hunk_tracker_handle.clone(),
                            actor_owned.agent.borrow().tool_bridge().toolset(),
                            None,
                        )
                        .unwrap();
                    let actor = Arc::new(actor_owned);
                    let drainer = actor.clone();
                    tasks.push(tokio::task::spawn_local(async move {
                        while let Some(event) = sampler_rx.recv().await {
                            drainer.handle_sampling_event(event).await;
                        }
                    }));
                    actor
                        .chat_state_handle
                        .push_user_messages_batch_and_ack(vec![ConversationItem::system(
                            "You are a test assistant.",
                        )])
                        .await
                        .unwrap();
                    let turn_actor = actor.clone();
                    let turn_task = tokio::task::spawn_local(async move {
                        let _ = run_native_history_prompt(
                            &turn_actor,
                            "answered slice shell compact turn 1",
                            "finding2-ans-shell-t1",
                        )
                        .await;
                    });
                    tokio::time::timeout(std::time::Duration::from_secs(10), crash_rx)
                        .await
                        .expect("Turn 1 must reach primary commit")
                        .unwrap();
                    turn_task.abort();
                    for task in tasks {
                        task.abort();
                    }
                    drop(persistence);
                }

                // Append a REAL (non-synthetic) ToolResult for CATALOG_CALL_ID onto disk so the
                // crashed Pending slice is an ANSWERED Rejected slice on restart!
                let real_result = ConversationItem::tool_result(CATALOG_CALL_ID, "real tool output");
                let line = xai_chat_state::persistence::native::history_jsonl(&[real_result])
                    .unwrap();
                let chat_file = directory.path().join("chat_history.jsonl");
                {
                    use std::io::Write;
                    let mut f = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&chat_file)
                        .unwrap();
                    f.write_all(&line).unwrap();
                    f.sync_all().unwrap();
                }

                // Phase 2: Reopen on real JsonlStorageAdapter -> boot strips ONLY Discovery.
                use crate::session::storage::StorageAdapter;
                let adapter =
                    crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                        directory.path().to_path_buf(),
                    );
                let loaded = adapter.load_session(&info).await.unwrap();
                let persistence2 = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::Wake,
                )
                .await
                .unwrap();
                let mut tasks2 = Vec::new();
                let (gateway_tx2, mut gateway_rx2) = tokio::sync::mpsc::unbounded_channel();
                tasks2.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx2.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));
                let (mut actor_owned2, _) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx2,
                    persistence2.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        persistence2.tx.clone(),
                    )),
                )
                .await;
                let mut sampling2 = actor_owned2
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling2.base_url = server.url();
                sampling2.model = "test".into();
                sampling2.api_backend = xai_grok_sampler::ApiBackend::Messages;
                sampling2.max_completion_tokens = Some(4096);
                sampling2.max_retries = Some(0);
                sampling2.supports_search_tool = true;
                let (event_tx2, _event_rx2) = tokio::sync::mpsc::unbounded_channel();
                let cancel2 = tokio_util::sync::CancellationToken::new();
                let restarted_handle = xai_chat_state::ChatStateActor::spawn(
                    loaded.chat_history.clone(),
                    sampling2,
                    Box::new(
                        crate::session::chat_persistence::ChannelChatPersistence::new(
                            persistence2.tx.clone(),
                        )
                        .with_loaded_history_pin(loaded.chat_pin),
                    ),
                    event_tx2,
                    cancel2.clone(),
                );
                let mut spawned_conv = loaded.chat_history;
                super::spawn::sync_spawned_conversation_after_bootstrap(
                    &restarted_handle,
                    &mut spawned_conv,
                )
                .await;
                assert!(
                    !spawned_conv
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                    "Discovery must be stripped from answered Rejected slice on restart"
                );
                assert!(
                    spawned_conv.iter().any(|item| matches!(
                        item,
                        ConversationItem::ToolResult(r)
                            if r.tool_call_id == CATALOG_CALL_ID && r.repair.is_none()
                    )),
                    "real ToolResult must be kept on restart"
                );
                super::spawn::install_spawned_conversation(&restarted_handle, spawned_conv);
                actor_owned2.chat_state_handle = restarted_handle;
                let mut credentials2 = actor_owned2.chat_state_handle.get_credentials().await;
                credentials2.api_key = Some("test-key".into());
                actor_owned2.chat_state_handle.update_credentials(credentials2);
                actor_owned2.session_info = info.clone();
                actor_owned2.max_retries = 0;
                actor_owned2.transient_retry_enabled = false;
                actor_owned2.memory.flush_config.enabled = false;
                actor_owned2.memory.dream_config.enabled = false;
                actor_owned2.memory.save_on_end = false;
                let (manager2, _models2) = manager_with_entries();
                let mut entry2 = super::support::entry_with_search_flag("test", true);
                entry2.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry2.api_base_url = Some(server.url());
                entry2.api_key = Some("test-key".into());
                manager2.insert_test_entry("test", entry2);
                manager2.set_current_model_id(acp::ModelId::new("test"));
                actor_owned2.models_manager = manager2;
                let (sampler_tx2, mut sampler_rx2) = tokio::sync::mpsc::unbounded_channel();
                actor_owned2.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx2,
                );
                actor_owned2.attach_non_interactive.set(true);
                actor_owned2.mcp_state.lock().await.finish_init();
                actor_owned2.mcp_state.lock().await.complete_init();
                let actor2 = Arc::new(actor_owned2);
                let drainer2 = actor2.clone();
                tasks2.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx2.recv().await {
                        drainer2.handle_sampling_event(event).await;
                    }
                }));

                // Run full shell compaction request planning + summary + install_compaction!
                actor2
                    .run_compact()
                    .await
                    .expect("shell run_compact must plan and commit cleanly after answered-slice strip");

                // Run a real Selected turn after compaction!
                let turn2 = run_native_history_prompt(
                    &actor2,
                    "selected turn after answered-slice strip and shell compact",
                    "finding2-ans-shell-t2",
                )
                .await;
                assert!(
                    turn2.is_ok(),
                    "Selected turn after strip + shell compaction must succeed: code={} msg={}",
                    catalog_error_field(&turn2, "code"),
                    catalog_error_field(&turn2, "message")
                );

                cancel2.cancel();
                for task in tasks2 {
                    task.abort();
                }
                drop(persistence2);
            });
        });
    });
}

/// Review Finding 2 shell-level end-to-end test on real `JsonlStorageAdapter`:
/// Constructs a partly-answered rejected primary window `[D_call, D_res, Assistant(c, d)]`
/// where `c` has a real `ToolResult` and sibling `d` has no result yet, confirms reload defers
/// stripping `D`, and then proves all three paths resolve cleanly without `InvalidHistory`:
/// (A) Next user turn (`run_native_history_prompt` -> `push_user_message` / integrity repair ->
///     `register_native_history_owner` -> reconcile -> Selected plan),
/// (B) `SwitchStore` Selected plan (`apply_switch_projection` WITHOUT prior `push_user_message`),
/// (C) `OwningPrimary` Selected turn (`process_conversation_turn_with_recovery` WITHOUT prior
///     `push_user_message`).
#[test]
fn finding2_review2_dangling_sibling_deferred_window_resolves_for_user_turn_and_selected_plans() {
    use xai_grok_sampling_types::conversation::native_search_history::*;

    #[derive(Clone, Copy)]
    enum Mode {
        NextUserTurn,
        SwitchStoreWithoutPush,
        OwningPrimaryWithoutPush,
    }

    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                for mode in [
                    Mode::NextUserTurn,
                    Mode::SwitchStoreWithoutPush,
                    Mode::OwningPrimaryWithoutPush,
                ] {
                    let server = MockInferenceServer::start().await.unwrap();
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("finding2 review2 ok"),
                    );

                    let directory = tempfile::tempdir().unwrap();
                    let session_id = format!("finding2-r2-{}", uuid::Uuid::new_v4());
                    let config = xai_grok_sampler::SamplerConfig {
                        base_url: server.url(),
                        model: "test".into(),
                        api_key: Some("test-key".into()),
                        api_backend: xai_grok_sampler::ApiBackend::Messages,
                        max_completion_tokens: Some(4096),
                        max_retries: Some(0),
                        ..Default::default()
                    };
                    let info = crate::session::info::Info {
                        id: acp::SessionId::new(session_id.clone()),
                        cwd: "/tmp".into(),
                    };
                    let persistence = crate::session::persistence::new_with_explicit_dir(
                        &info,
                        directory.path().to_path_buf(),
                        acp::ModelId::new("test"),
                        xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                        "test".into(),
                        crate::session::persistence::ExplicitSessionOpen::New {
                            identity: None,
                            next_trace_turn: None,
                        },
                    )
                    .await
                    .unwrap();
                    let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                    let mut tasks = Vec::new();
                    tasks.push(tokio::task::spawn_local(async move {
                        while let Some(message) = gateway_rx.recv().await {
                            if let xai_acp_lib::AcpClientMessage::SessionNotification(args) =
                                message
                            {
                                let _ = args.response_tx.send(Ok(()));
                            }
                        }
                    }));
                    let (mut actor_owned, _session_event_rx) =
                        create_test_actor_with_chat_persistence(
                            0,
                            256_000,
                            85,
                            gateway_tx,
                            persistence.tx.clone(),
                            Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                                persistence.tx.clone(),
                            )),
                        )
                        .await;
                    let mut sampling = actor_owned
                        .chat_state_handle
                        .get_sampling_config()
                        .await
                        .unwrap();
                    sampling.base_url = server.url();
                    sampling.model = "test".into();
                    sampling.api_backend = xai_grok_sampler::ApiBackend::Messages;
                    sampling.max_completion_tokens = Some(4096);
                    sampling.max_retries = Some(0);
                    sampling.supports_search_tool = true;
                    let (chat_event_tx, _chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
                    let cancel_token = tokio_util::sync::CancellationToken::new();
                    actor_owned.chat_state_handle = xai_chat_state::ChatStateActor::spawn(
                        Vec::new(),
                        sampling,
                        Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                            persistence.tx.clone(),
                        )),
                        chat_event_tx,
                        cancel_token.clone(),
                    );
                    actor_owned.session_info = info.clone();
                    actor_owned.memory.save_on_end = false;
                    let (manager, _models) = manager_with_entries();
                    let mut entry = super::support::entry_with_search_flag("test", true);
                    entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                    entry.api_base_url = Some(server.url());
                    entry.api_key = Some("test-key".into());
                    manager.insert_test_entry("test", entry);
                    manager.set_current_model_id(acp::ModelId::new("test"));
                    actor_owned.models_manager = manager;
                    let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                    actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                        config,
                        xai_grok_sampler::RetryPolicy {
                            max_retries: 0,
                            ..Default::default()
                        },
                        sampler_tx,
                    );
                    actor_owned.attach_non_interactive.set(true);
                    actor_owned.mcp_state.lock().await.finish_init();
                    actor_owned.mcp_state.lock().await.complete_init();
                    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                        "required":["target"],"additionalProperties":false});
                    actor_owned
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
                            Some(schema),
                        )
                        .unwrap();
                    actor_owned
                        .workspace_ops
                        .bind_local_session(
                            &actor_owned.session_id_string(),
                            actor_owned.tool_context.cwd.as_path().to_path_buf(),
                            actor_owned.tool_context.hunk_tracker_handle.clone(),
                            actor_owned.agent.borrow().tool_bridge().toolset(),
                            None,
                        )
                        .unwrap();
                    let actor = Arc::new(actor_owned);
                    let drainer = actor.clone();
                    tasks.push(tokio::task::spawn_local(async move {
                        while let Some(event) = sampler_rx.recv().await {
                            drainer.handle_sampling_event(event).await;
                        }
                    }));

                    // Seed a partly-answered rejected primary slice:
                    // [User, Discovery(call), Discovery(res), Assistant(c_done, d_dangling), ToolResult(c_done)]
                    actor
                        .chat_state_handle
                        .push_user_message_and_ack(ConversationItem::user("r2 turn 1"))
                        .await
                        .unwrap();
                    let d_call = serde_json::json!({
                        "type": "server_tool_use",
                        "id": "srv_r2_1",
                        "name": "tool_search_tool_regex",
                        "input": {"query": "r2"}
                    });
                    let d_res = serde_json::json!({
                        "type": "tool_search_tool_result",
                        "tool_use_id": "srv_r2_1",
                        "content": {"type": "tool_search_tool_search_result", "tool_references": []}
                    });
                    let slice_items = vec![
                        ConversationItem::Discovery {
                            item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                                d_call.clone(),
                            )
                            .unwrap(),
                        },
                        ConversationItem::Discovery {
                            item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                                d_res.clone(),
                            )
                            .unwrap(),
                        },
                        ConversationItem::assistant_tool_calls(vec![
                            xai_grok_sampling_types::conversation::ToolCall {
                                namespace: None,
                                id: "c_r2_done".into(),
                                name: "catalog__lookup".into(),
                                arguments: "{}".into(),
                            },
                            xai_grok_sampling_types::conversation::ToolCall {
                                namespace: None,
                                id: "d_r2_dangling".into(),
                                name: "catalog__lookup".into(),
                                arguments: "{}".into(),
                            },
                        ]),
                    ];
                    let view_digests: Vec<String> = slice_items
                        .iter()
                        .map(|item| {
                            xai_chat_state::persistence::native::history_boundary(
                                std::slice::from_ref(item),
                            )
                            .unwrap()
                            .digest
                        })
                        .collect();
                    let call_c_raw = serde_json::json!({
                        "type": "tool_use",
                        "id": "c_r2_done",
                        "name": "catalog__lookup",
                        "input": {}
                    });
                    let call_d_raw = serde_json::json!({
                        "type": "tool_use",
                        "id": "d_r2_dangling",
                        "name": "catalog__lookup",
                        "input": {}
                    });
                    let attempt = std::sync::Arc::new(NativeAttemptEvidence {
                        attempt: 1,
                        admitted: true,
                        response_started: true,
                        provider_response_id: Some(serde_json::json!("msg_r2_1")),
                        source_stop_reason: Some("tool_use".into()),
                        stream_complete: true,
                        status: NativeResponseStatus::Accepted,
                        blocks: vec![
                            NativeCapturedBlock {
                                wire_index: 0,
                                arrival_ordinal: 0,
                                raw: d_call.to_string(),
                                partial_json: None,
                                state: NativeBlockState::ClosedFaithful,
                            },
                            NativeCapturedBlock {
                                wire_index: 1,
                                arrival_ordinal: 1,
                                raw: d_res.to_string(),
                                partial_json: None,
                                state: NativeBlockState::ClosedFaithful,
                            },
                            NativeCapturedBlock {
                                wire_index: 2,
                                arrival_ordinal: 2,
                                raw: call_c_raw.to_string(),
                                partial_json: None,
                                state: NativeBlockState::ClosedFaithful,
                            },
                            NativeCapturedBlock {
                                wire_index: 3,
                                arrival_ordinal: 3,
                                raw: call_d_raw.to_string(),
                                partial_json: None,
                                state: NativeBlockState::ClosedFaithful,
                            },
                        ],
                        usage: std::collections::BTreeMap::new(),
                        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
                        latency_ms: Some(1),
                        http_dispatches: 1,
                        observed_bytes: 512,
                        failed_block: None,
                        view_roles: vec![
                            Some((0, "discovery".into())),
                            Some((1, "discovery".into())),
                            Some((2, "assistant".into())),
                        ],
                        view_digests,
                    });
                    let lease = actor
                        .chat_state_handle
                        .begin_native_primary_capture(
                            session_id.clone(),
                            "r2-req-1".into(),
                            1,
                            None,
                        )
                        .await
                        .unwrap();
                    actor
                        .chat_state_handle
                        .append_native_evidence(
                            "r2-req-1".into(),
                            lease.clone(),
                            NativeEvidenceEvent::Attempt(attempt),
                        )
                        .await
                        .unwrap();
                    for item in &slice_items {
                        actor.chat_state_handle.push_model_output(item.clone());
                    }
                    actor
                        .chat_state_handle
                        .append_native_evidence(
                            "r2-req-1".into(),
                            lease.clone(),
                            NativeEvidenceEvent::End,
                        )
                        .await
                        .unwrap();
                    actor
                        .chat_state_handle
                        .resolve_native_primary(
                            lease,
                            xai_chat_state::persistence::native::NativePrimaryDecision::Rejected,
                        )
                        .await
                        .unwrap();
                    actor
                        .chat_state_handle
                        .push_tool_result(ConversationItem::tool_result("c_r2_done", "c ok"));
                    let _ = actor.chat_state_handle.get_conversation().await;

                    // Precondition: reload defers stripping Discovery while d_r2_dangling is dangling.
                    assert!(
                        actor
                            .chat_state_handle
                            .reload_native_history_from_disk()
                            .await
                            .unwrap()
                    );
                    let conv_deferred = actor.chat_state_handle.get_conversation().await;
                    assert!(
                        conv_deferred
                            .iter()
                            .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                        "precondition: reload must defer stripping while sibling d_r2_dangling has no ToolResult"
                    );

                    match mode {
                        Mode::NextUserTurn => {
                            let res = run_native_history_prompt(
                                &actor,
                                "r2 next user turn",
                                "r2-next-user",
                            )
                            .await;
                            assert!(
                                res.is_ok(),
                                "next user turn must repair dangling sibling, strip Discovery, and plan Selected without InvalidHistory: code={} msg={}",
                                catalog_error_field(&res, "code"),
                                catalog_error_field(&res, "message"),
                            );
                        }
                        Mode::SwitchStoreWithoutPush => {
                            let cfg = actor
                                .chat_state_handle
                                .get_sampling_config()
                                .await
                                .unwrap();
                            let declared_tools = actor
                                .agent
                                .borrow()
                                .tool_bridge()
                                .tool_definitions()
                                .await;
                            let route = xai_grok_sampling_types::conversation::projection::TargetRoute::new(
                                cfg.api_backend.clone(),
                                xai_grok_sampling_types::conversation::projection::model_boundary_class(&cfg.model),
                                xai_grok_sampling_types::SearchAdmission::for_row(
                                    cfg.supports_search_tool,
                                    &declared_tools,
                                ),
                            );
                            let outcome = actor
                                .apply_switch_projection(
                                    &cfg.model,
                                    None,
                                    &route,
                                    NativeHistoryRequirement::Selected,
                                )
                                .await;
                            let detail = match &outcome {
                                super::switch_projection::SwitchProjectionOutcome::Native(Ok(changed)) => {
                                    format!("Native(Ok({changed}))")
                                }
                                super::switch_projection::SwitchProjectionOutcome::Native(Err(reason)) => {
                                    format!("Native(Err({reason:?}))")
                                }
                                _ => "NonNative".to_owned(),
                            };
                            assert!(
                                matches!(
                                    outcome,
                                    super::switch_projection::SwitchProjectionOutcome::Native(Ok(_))
                                ),
                                "SwitchStore Selected plan without push_user_message must resolve deferred dangling window instead of wedging: {detail}"
                            );
                        }
                        Mode::OwningPrimaryWithoutPush => {
                            actor
                                .session_turn_active
                                .store(true, std::sync::atomic::Ordering::Release);
                            let mut salvage = super::length_salvage::LengthSalvage::new(None);
                            let mut sampling_totals = Default::default();
                            let res = actor
                                .process_conversation_turn_with_recovery(
                                    "r2-owning-no-push",
                                    None,
                                    None,
                                    None,
                                    &mut salvage,
                                    &mut sampling_totals,
                                )
                                .await;
                            actor
                                .session_turn_active
                                .store(false, std::sync::atomic::Ordering::Release);
                            assert!(
                                res.is_ok(),
                                "OwningPrimary Selected plan without push_user_message must resolve deferred dangling window instead of wedging: code={} msg={}",
                                catalog_error_field(&res, "code"),
                                catalog_error_field(&res, "message"),
                            );
                        }
                    }

                    // In ALL modes: Discovery must be stripped, real ToolResult(c_r2_done) kept,
                    // and d_r2_dangling repaired with a stamped synthetic ToolResult!
                    let conv_after = actor.chat_state_handle.get_conversation().await;
                    assert!(
                        !conv_after
                            .iter()
                            .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                        "deferred Discovery must be stripped after resolving dangling sibling"
                    );
                    assert!(
                        conv_after.iter().any(|item| matches!(
                            item,
                            ConversationItem::ToolResult(r)
                                if r.tool_call_id == "c_r2_done" && r.repair.is_none()
                        )),
                        "real ToolResult(c_r2_done) must be preserved"
                    );
                    assert!(
                        conv_after.iter().any(|item| matches!(
                            item,
                            ConversationItem::ToolResult(r)
                                if r.tool_call_id == "d_r2_dangling" && r.repair.is_some()
                        )),
                        "dangling sibling d_r2_dangling must be repaired with a stamped synthetic ToolResult"
                    );

                    cancel_token.cancel();
                    for task in tasks {
                        task.abort();
                    }
                    drop(persistence);
                }
            });
        });
    });
}

/// Review Finding 3 shell-level test on real `JsonlStorageAdapter`:
/// When `reload_after_reject` cannot clear (FIFO reload already failed inside `handle_command`),
/// manual `/compact` (`install_compaction_with_recovery`) must NOT futilely retry `ReloadPending`
/// via `reload_native_history_from_disk()` (which would issue a redundant disk read and emit a
/// spurious `reload_disk`/`reload_pending` refusal).
#[test]
fn finding2_review3_manual_compact_does_not_futilely_retry_reload_pending() {
    xai_grok_telemetry::unified_log::redirect_to_temp_for_tests();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("r3 turn 1 ok"),
                );

                let directory = tempfile::tempdir().unwrap();
                let session_id = format!("finding2-r3-{}", uuid::Uuid::new_v4());
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(session_id.clone()),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();

                let fail_next_capture = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let fail_reads = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let read_count_during_compact = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let count_reads = Arc::new(std::sync::atomic::AtomicBool::new(false));

                let (proxy_tx, mut proxy_rx) =
                    tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                let real_tx = persistence.tx.clone();
                let fail_capture_p = fail_next_capture.clone();
                let fail_reads_p = fail_reads.clone();
                let read_count_p = read_count_during_compact.clone();
                let count_reads_p = count_reads.clone();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(msg) = proxy_rx.recv().await {
                        match msg {
                            PersistenceMsg::PersistNativeCheckpointAndAck {
                                write,
                                respond_to,
                                ..
                            } if !write.transaction.starts_with("primary:")
                                && fail_capture_p
                                    .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                            {
                                fail_reads_p.store(true, std::sync::atomic::Ordering::SeqCst);
                                let _ = respond_to.send(Err(
                                    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate,
                                ));
                            }
                            PersistenceMsg::ReadNativeHistory { respond_to }
                                if fail_reads_p.load(std::sync::atomic::Ordering::SeqCst) =>
                            {
                                if count_reads_p.load(std::sync::atomic::Ordering::SeqCst) {
                                    read_count_p.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                }
                                let _ = respond_to.send(Err(
                                    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
                                ));
                            }
                            other => {
                                let _ = real_tx.send(other);
                            }
                        }
                    }
                }));

                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));

                let (mut actor_owned, session_event_rx) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx.clone(),
                    )),
                )
                .await;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampler::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                let (chat_event_tx, chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
                let cancel_token = tokio_util::sync::CancellationToken::new();
                actor_owned.chat_state_handle = xai_chat_state::ChatStateActor::spawn(
                    Vec::new(),
                    sampling,
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        proxy_tx,
                    )),
                    chat_event_tx,
                    cancel_token.clone(),
                );
                actor_owned.session_info = info.clone();
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(super::run_session(
                    actor.clone(),
                    cmd_rx,
                    chat_event_rx,
                    session_event_rx,
                    None,
                    Arc::new(parking_lot::Mutex::new(
                        xai_grok_workspace::file_system::CodebaseIndexManager::new(),
                    )),
                    std::path::PathBuf::from("/tmp"),
                    crate::session::fs_watch::FsWatchCapabilities::none(),
                )));
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Seed a system message so manual compaction can summarize.
                actor
                    .chat_state_handle
                    .push_user_messages_batch_and_ack(vec![ConversationItem::system(
                        "You are a test assistant.",
                    )])
                    .await
                    .unwrap();

                // Turn 1 establishes a real on-disk checkpoint.
                assert!(
                    run_native_history_prompt(&actor, "r3 turn 1", "r3-t1")
                        .await
                        .is_ok()
                );

                // Fail a capture write (sets `reload_after_reject = true`), and the proxy arms
                // `fail_reads` on that failure so `reload_after_reject_timeout()` cannot clear
                // `reload_after_reject`.
                fail_next_capture.store(true, std::sync::atomic::Ordering::SeqCst);
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(gap_catalog_response("r3_t2")),
                );
                let _ = run_native_history_prompt(&actor, "r3 turn 2 fail", "r3-t2").await;

                // Now run full manual `/compact` (`actor.run_compact()`) and verify it does NOT
                // trigger a futile `reload_native_history_from_disk()` retry on `ReloadPending`.
                server.enqueue_response("/v1/messages", gap_summary_sse("r3 compact summary"));
                let _ = actor.chat_state_handle.get_conversation().await;
                count_reads.store(true, std::sync::atomic::Ordering::SeqCst);
                let err = actor
                    .run_compact()
                    .await
                    .expect_err("manual /compact must fail with ReloadPending when reload cannot settle");
                count_reads.store(false, std::sync::atomic::Ordering::SeqCst);

                assert!(
                    err.to_string().contains("reload_pending"),
                    "error must name reload_pending: {err}"
                );
                assert!(
                    read_count_during_compact.load(std::sync::atomic::Ordering::SeqCst) >= 1,
                    "FIFO reload path must have attempted to read disk"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let entries = gap_session_unified_entries(&session_id);
                assert!(
                    !entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.refused"
                            && e["ctx"]["site"] == "reload_disk"
                            && e["ctx"]["branch"] == "reload_pending"
                    }),
                    "must NOT emit futile reload_disk/reload_pending refusal from install_compaction_with_recovery: {entries:?}"
                );
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.compaction.not_acked"
                            && e["ctx"]["reason"] == "reload_pending"
                    }),
                    "must record shell.compaction.not_acked with reason=reload_pending: {entries:?}"
                );

                cancel_token.cancel();
                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Review Finding 5 shell-level test on real `JsonlStorageAdapter`:
/// Proves the Selected stale-durable retry (`turn.rs` -> `reload_native_history_from_disk()`)
/// still succeeds end-to-end on a legitimate stale-durable case (`LandTimedOutWrite` advancing
/// disk to a valid same-lineage `G + 1` checkpoint right before `finalize_native_history_primary`).
#[test]
fn finding2_review5_selected_stale_durable_retry_succeeds_with_stricter_reload() {
    use super::switch_projection::{NativeHistoryBeforeFinalize, NATIVE_HISTORY_BEFORE_FINALIZE};

    xai_grok_telemetry::unified_log::redirect_to_temp_for_tests();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(catalog_first_response()),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("r5 turn 1 ok"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("r5 turn 2 after reload ok"),
                );

                let directory = tempfile::tempdir().unwrap();
                let session_id = format!("finding2-r5-{}", uuid::Uuid::new_v4());
                let config = xai_grok_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(session_id.clone()),
                    cwd: "/tmp".into(),
                };
                let persistence = crate::session::persistence::new_with_explicit_dir(
                    &info,
                    directory.path().to_path_buf(),
                    acp::ModelId::new("test"),
                    xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
                    "test".into(),
                    crate::session::persistence::ExplicitSessionOpen::New {
                        identity: None,
                        next_trace_turn: None,
                    },
                )
                .await
                .unwrap();
                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut tasks = Vec::new();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(message) = gateway_rx.recv().await {
                        if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                            let _ = args.response_tx.send(Ok(()));
                        }
                    }
                }));
                let (mut actor_owned, session_event_rx) = create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence.tx.clone(),
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        persistence.tx.clone(),
                    )),
                )
                .await;
                let mut sampling = actor_owned
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap();
                sampling.base_url = server.url();
                sampling.model = "test".into();
                sampling.api_backend = xai_grok_sampler::ApiBackend::Messages;
                sampling.max_completion_tokens = Some(4096);
                sampling.max_retries = Some(0);
                sampling.supports_search_tool = true;
                let (chat_event_tx, chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
                let cancel_token = tokio_util::sync::CancellationToken::new();
                actor_owned.chat_state_handle = xai_chat_state::ChatStateActor::spawn(
                    Vec::new(),
                    sampling,
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        persistence.tx.clone(),
                    )),
                    chat_event_tx,
                    cancel_token.clone(),
                );
                actor_owned.session_info = info.clone();
                actor_owned.memory.save_on_end = false;
                let (manager, _models) = manager_with_entries();
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                manager.insert_test_entry("test", entry);
                manager.set_current_model_id(acp::ModelId::new("test"));
                actor_owned.models_manager = manager;
                let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
                actor_owned.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                    config,
                    xai_grok_sampler::RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    sampler_tx,
                );
                actor_owned.attach_non_interactive.set(true);
                actor_owned.mcp_state.lock().await.finish_init();
                actor_owned.mcp_state.lock().await.complete_init();
                let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let schema = json!({"type":"object","properties":{"target":{"type":"string"}},
                    "required":["target"],"additionalProperties":false});
                actor_owned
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
                        Some(schema),
                    )
                    .unwrap();
                actor_owned
                    .workspace_ops
                    .bind_local_session(
                        &actor_owned.session_id_string(),
                        actor_owned.tool_context.cwd.as_path().to_path_buf(),
                        actor_owned.tool_context.hunk_tracker_handle.clone(),
                        actor_owned.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let actor = Arc::new(actor_owned);
                let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                tasks.push(tokio::task::spawn_local(super::run_session(
                    actor.clone(),
                    cmd_rx,
                    chat_event_rx,
                    session_event_rx,
                    None,
                    Arc::new(parking_lot::Mutex::new(
                        xai_grok_workspace::file_system::CodebaseIndexManager::new(),
                    )),
                    std::path::PathBuf::from("/tmp"),
                    crate::session::fs_watch::FsWatchCapabilities::none(),
                )));
                let drainer = actor.clone();
                tasks.push(tokio::task::spawn_local(async move {
                    while let Some(event) = sampler_rx.recv().await {
                        drainer.handle_sampling_event(event).await;
                    }
                }));

                // Turn 1 writes a valid compound checkpoint at generation G on disk.
                let t1 = run_native_history_prompt(&actor, "r5 base turn", "r5-t1").await;
                assert!(
                    t1.is_ok(),
                    "Turn 1 must succeed: code={} msg={}",
                    catalog_error_field(&t1, "code"),
                    catalog_error_field(&t1, "message")
                );
                let gen_before = actor
                    .chat_state_handle
                    .read_native_history()
                    .await
                    .unwrap()
                    .checkpoint
                    .unwrap()
                    .record
                    .generation;

                // Turn 2: advance disk to valid same-lineage gen G + 1 right before finalize,
                // triggering StaleHistoryDurable -> stricter reload_native_history_from_disk() -> retry.
                let slot = std::rc::Rc::new(std::cell::RefCell::new(
                    std::collections::VecDeque::from([
                        NativeHistoryBeforeFinalize::LandTimedOutWrite,
                    ]),
                ));
                let t2 = NATIVE_HISTORY_BEFORE_FINALIZE
                    .scope(
                        slot,
                        run_native_history_prompt(&actor, "r5 stale durable retry turn", "r5-t2"),
                    )
                    .await;
                assert!(
                    t2.is_ok(),
                    "legitimate stale-durable retry must still succeed with stricter reload_native_history_from_disk: code={} msg={}",
                    catalog_error_field(&t2, "code"),
                    catalog_error_field(&t2, "message")
                );
                let gen_after = actor
                    .chat_state_handle
                    .read_native_history()
                    .await
                    .unwrap()
                    .checkpoint
                    .unwrap()
                    .record
                    .generation;
                assert!(
                    gen_after > gen_before + 1,
                    "disk generation must advance past the late-landed G+1 checkpoint: before={gen_before}, after={gen_after}"
                );
                assert!(
                    server.requests().into_iter().any(|request| {
                        serde_json::to_string(&request.body)
                            .unwrap_or_default()
                            .contains("r5 stale durable retry turn")
                    }),
                    "Turn 2 must actually send after reloading disk checkpoint"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let entries = gap_session_unified_entries(&session_id);
                assert!(
                    entries.iter().any(|e| {
                        e["msg"] == "shell.native_history.refused"
                            && e["ctx"]["site"] == "commit_projection"
                            && e["ctx"]["reason"] == "StaleHistoryDurable"
                    }),
                    "must observe StaleHistoryDurable before retry succeeded: {entries:?}"
                );
                gap_assert_unified_hygiene(&entries, directory.path(), &[]);

                cancel_token.cancel();
                for task in tasks {
                    task.abort();
                }
                drop(persistence);
            });
        });
    });
}

/// Formal N1 end-to-end real-disk test (`MCR2_scope_restart` counterexample):
/// 1. Latch a `Content`-class failure (`Fidelity`) from a refused `capture_build` while the bad
///    response is retained in `chat_history.jsonl`.
/// 2. Drop and rebuild `ChatStateActor` + `SessionPersistence` from the SAME session directory on
///    real `JsonlStorageAdapter` (simulating a full process restart).
///    - Assert the content latch is STILL in force (`read_native_history` returns `Err(Fidelity)`).
///    - Assert manual `/compact` keeping the bad response in the recent tail STILL refuses recovery
///      with `Err(Fidelity)`.
///    - Assert an in-process `reload_native_history_from_disk()` also preserves the content latch.
/// 3. Compact the bad response away completely -> manual `/compact` recovery clears the latch both
///    in memory and on disk.
/// 4. Restart again from the same session directory -> assert the latch stays CLEAR after restart.
#[test]
fn finding2_gaps3_n1_content_latch_survives_real_disk_restart_and_reload() {
    use xai_chat_state::persistence::native::history_boundary;
    use xai_grok_sampling_types::conversation::native_search_history::*;

    xai_grok_telemetry::unified_log::redirect_to_temp_for_tests();
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), move || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let directory = tempfile::tempdir().unwrap();
                let session_id = format!("finding2-n1-{}", uuid::Uuid::new_v4());
                let info = crate::session::info::Info {
                    id: acp::SessionId::new(session_id.clone()),
                    cwd: "/tmp".into(),
                };
                let sampler_cfg = xai_grok_sampler::SamplerConfig {
                    base_url: "http://127.0.0.1:1".into(),
                    model: "test".into(),
                    api_key: Some("test-key".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let sampling_cfg = xai_grok_sampling_types::SamplingConfig {
                    base_url: "http://127.0.0.1:1".into(),
                    model: "test".into(),
                    api_backend: xai_grok_sampling_types::ApiBackend::Messages,
                    context_window: std::num::NonZeroU64::new(128_000).unwrap(),
                    ..Default::default()
                };
                let u_bad = ConversationItem::user("n1 turn with bad capture");
                let a_bad = ConversationItem::assistant("n1 bad response retained on disk");

                // --- Process 1: latch Fidelity on capture_build and retain a_bad on disk ---
                {
                    let persistence = crate::session::persistence::new_with_explicit_dir(
                        &info,
                        directory.path().to_path_buf(),
                        acp::ModelId::new("test"),
                        xai_grok_sampler::SamplingClient::new(sampler_cfg.clone()).unwrap(),
                        "test".into(),
                        crate::session::persistence::ExplicitSessionOpen::New {
                            identity: None,
                            next_trace_turn: None,
                        },
                    )
                    .await
                    .unwrap();
                    let chat_persistence =
                        crate::session::chat_persistence::ChannelChatPersistence::from_handle(
                            &persistence,
                        );
                    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
                    let cancel = tokio_util::sync::CancellationToken::new();
                    let handle = xai_chat_state::ChatStateActor::spawn(
                        vec![],
                        sampling_cfg.clone(),
                        Box::new(chat_persistence),
                        event_tx,
                        cancel.clone(),
                    );
                    handle.push_user_message(u_bad.clone());
                    let lease = handle
                        .begin_native_primary_capture(
                            session_id.clone(),
                            "n1-req-bad".into(),
                            1,
                            None,
                        )
                        .await
                        .expect("begin_native_primary_capture");
                    let bad_attempt = NativeAttemptEvidence {
                        attempt: 1,
                        admitted: true,
                        response_started: true,
                        provider_response_id: Some(serde_json::json!("resp-n1-bad")),
                        source_stop_reason: Some("end_turn".into()),
                        stream_complete: true,
                        status: NativeResponseStatus::Accepted,
                        blocks: vec![NativeCapturedBlock {
                            wire_index: 0,
                            arrival_ordinal: 0,
                            raw: "{invalid-json-n1".into(),
                            state: NativeBlockState::ClosedFaithful,
                            partial_json: None,
                        }],
                        usage: Default::default(),
                        messages_metadata: NativeMessagesCapture::allocation_probe(
                            &Default::default(),
                            Some("end_turn"),
                            NativeResponseStatus::Accepted,
                        ),
                        latency_ms: Some(1),
                        http_dispatches: 1,
                        observed_bytes: 16,
                        failed_block: None,
                        view_roles: vec![None],
                        view_digests: vec![
                            history_boundary(std::slice::from_ref(&a_bad))
                                .unwrap()
                                .digest,
                        ],
                    };
                    let err = handle
                        .append_native_evidence(
                            lease.request().to_owned(),
                            lease.clone(),
                            NativeEvidenceEvent::Attempt(Arc::new(bad_attempt)),
                        )
                        .await
                        .expect_err("malformed block must refuse capture_build with Fidelity");
                    assert_eq!(err, NativeUnavailable::Fidelity);
                    handle
                        .append_native_evidence(
                            lease.request().to_owned(),
                            lease.clone(),
                            NativeEvidenceEvent::End,
                        )
                        .await
                        .unwrap();
                    handle.push_model_output(a_bad.clone());
                    // Synchronize ChatStateActor before flushing SessionPersistence so
                    // `PersistMessage(a_bad)` is guaranteed enqueued ahead of `FlushAndAck`.
                    let _ = handle.get_conversation().await;
                    let (flush_tx, flush_rx) = tokio::sync::oneshot::channel();
                    persistence
                        .tx
                        .send(PersistenceMsg::FlushAndAck {
                            respond_to: flush_tx,
                        })
                        .unwrap();
                    flush_rx.await.unwrap().unwrap();
                    cancel.cancel();
                    drop(handle);
                    drop(persistence);
                }

                // --- Process 2 (restart from same session dir): latch MUST survive ---
                {
                    let loaded_history =
                        xai_chat_state::persistence::native::strict_history_jsonl(
                            &std::fs::read(directory.path().join("chat_history.jsonl")).unwrap(),
                        )
                        .unwrap();
                    assert!(
                        loaded_history.len() >= 2,
                        "restarted session must load u_bad + a_bad from disk"
                    );
                    let persistence = crate::session::persistence::new_with_explicit_dir(
                        &info,
                        directory.path().to_path_buf(),
                        acp::ModelId::new("test"),
                        xai_grok_sampler::SamplingClient::new(sampler_cfg.clone()).unwrap(),
                        "test".into(),
                        crate::session::persistence::ExplicitSessionOpen::Wake,
                    )
                    .await
                    .unwrap();
                    let chat_persistence =
                        crate::session::chat_persistence::ChannelChatPersistence::from_handle(
                            &persistence,
                        );
                    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
                    let cancel = tokio_util::sync::CancellationToken::new();
                    let handle = xai_chat_state::ChatStateActor::spawn(
                        loaded_history,
                        sampling_cfg.clone(),
                        Box::new(chat_persistence),
                        event_tx,
                        cancel.clone(),
                    );

                    // Content latch MUST still be in force immediately after restart.
                    let read_after_restart = handle.read_native_history().await;
                    assert_eq!(
                        read_after_restart.err(),
                        Some(NativeUnavailable::Fidelity),
                        "N1: content latch MUST survive process restart"
                    );

                    // In-process reload from disk MUST NOT clear the content latch.
                    let _ = handle.reload_native_history_from_disk().await;
                    assert_eq!(
                        handle.read_native_history().await.err(),
                        Some(NativeUnavailable::Fidelity),
                        "N1: in-process reload_native_history_from_disk MUST preserve content latch"
                    );

                    // Manual /compact that still retains `a_bad` MUST NOT clear after restart.
                    assert!(
                        handle
                            .replace_conversation_guarded_acked(vec![
                                ConversationItem::user("[compacted keeping bad]"),
                                a_bad.clone(),
                            ])
                            .await
                    );
                    let rec_retained = handle.recover_native_history_after_manual_compact().await;
                    assert_eq!(
                        rec_retained,
                        Err(NativeUnavailable::Fidelity),
                        "N1: manual compact recovery MUST refuse after restart while cause is retained"
                    );

                    // Compact `a_bad` away completely -> recovery clears memory + disk latch.
                    assert!(
                        handle
                            .replace_conversation_guarded_acked(vec![ConversationItem::user(
                                "[compacted away bad]",
                            )])
                            .await
                    );
                    let rec_cleared = handle.recover_native_history_after_manual_compact().await;
                    assert_eq!(
                        rec_cleared,
                        Ok(Some(NativeUnavailable::Fidelity)),
                        "N1: manual compact recovery MUST clear once cause is compacted away"
                    );
                    assert!(
                        handle.read_native_history().await.is_ok(),
                        "N1: native history must be available after verified clear"
                    );

                    let (flush_tx, flush_rx) = tokio::sync::oneshot::channel();
                    persistence
                        .tx
                        .send(PersistenceMsg::FlushAndAck {
                            respond_to: flush_tx,
                        })
                        .unwrap();
                    flush_rx.await.unwrap().unwrap();
                    cancel.cancel();
                    drop(handle);
                    drop(persistence);
                }

                // --- Process 3 (restart after cause was compacted away and cleared): MUST be clear ---
                {
                    let loaded_history =
                        xai_chat_state::persistence::native::strict_history_jsonl(
                            &std::fs::read(directory.path().join("chat_history.jsonl")).unwrap(),
                        )
                        .unwrap();
                    let persistence = crate::session::persistence::new_with_explicit_dir(
                        &info,
                        directory.path().to_path_buf(),
                        acp::ModelId::new("test"),
                        xai_grok_sampler::SamplingClient::new(sampler_cfg.clone()).unwrap(),
                        "test".into(),
                        crate::session::persistence::ExplicitSessionOpen::Wake,
                    )
                    .await
                    .unwrap();
                    let chat_persistence =
                        crate::session::chat_persistence::ChannelChatPersistence::from_handle(
                            &persistence,
                        );
                    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
                    let cancel = tokio_util::sync::CancellationToken::new();
                    let handle = xai_chat_state::ChatStateActor::spawn(
                        loaded_history,
                        sampling_cfg.clone(),
                        Box::new(chat_persistence),
                        event_tx,
                        cancel.clone(),
                    );
                    assert!(
                        handle.read_native_history().await.is_ok(),
                        "N1: restart after cause compacted away and cleared MUST come back clear"
                    );
                    cancel.cancel();
                    drop(handle);
                    drop(persistence);
                }
            });
        });
    });
}

/// Adversarial review N1 storage tests:
/// (1) `read_native_content_latch` on a brand-new session whose `session_dir` does not exist yet
///     must return `Ok(None)` (not `Err(Persistence)` from `HistoryIoLocks::acquire`).
/// (2) `copy_session_data` on a session carrying `native_content_latch.json` must preserve the
///     content latch in the child session (re-stamped to child lineage on verbatim copy, and
///     promoted to `Unknown` on in-place transformed copies like `strip_reasoning`).
#[test]
fn finding2_gaps3_review_n1_missing_session_dir_read_and_copy_preserves_latch() {
    use crate::session::storage::{CopySessionOptions, StorageAdapter};
    use xai_chat_state::persistence::native::{
        NATIVE_CONTENT_LATCH_SCHEMA_VERSION, NativeContentLatchCause, NativeContentLatchState,
        NativePersistedContentLatch, history_boundary,
    };
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

    super::length_salvage_tests::block_on_session(move || {
        super::length_salvage_tests::current_thread_local(async move {
            let root = tempfile::tempdir().unwrap();
            let adapter =
                crate::session::storage::jsonl::JsonlStorageAdapter::with_root(
                    root.path().to_path_buf(),
                );

            // (1) Missing session_dir -> read_native_content_latch returns Ok(None).
            let missing_info = crate::session::info::Info {
                id: acp::SessionId::new(format!("missing-dir-{}", uuid::Uuid::new_v4())),
                cwd: "/tmp".into(),
            };
            let res = adapter.read_native_content_latch(&missing_info).await;
            assert_eq!(
                res,
                Ok(None),
                "N1 review: read_native_content_latch on missing session_dir must return Ok(None)"
            );

            // (2) Source session with a persisted content latch (no native_history/ dir yet).
            let src_id = format!("copy-src-{}", uuid::Uuid::new_v4());
            let src_info = crate::session::info::Info {
                id: acp::SessionId::new(src_id.clone()),
                cwd: "/tmp".into(),
            };
            let a_bad = ConversationItem::assistant("bad response in source session");
            let u_bad = ConversationItem::user("user turn");
            adapter
                .init_session(&src_info, crate::session::persistence::default_model_id())
                .await
                .unwrap();
            adapter
                .replace_chat_history(&src_info, &[u_bad.clone(), a_bad.clone()])
                .await
                .unwrap();
            let cause = NativeContentLatchCause {
                request: "req-copy-bad".into(),
                lease: 1,
                turn: 1,
                item_digests: [history_boundary(std::slice::from_ref(&a_bad))
                    .unwrap()
                    .digest]
                .into_iter()
                .collect(),
                call_ids: Default::default(),
            };
            let latch = NativePersistedContentLatch {
                schema_version: NATIVE_CONTENT_LATCH_SCHEMA_VERSION,
                lineage: Some(src_id.clone()),
                reason: NativeUnavailable::Fidelity,
                state: NativeContentLatchState::Causes(vec![cause.clone()]),
                prior_codex_digests: Vec::new(),
            };
            adapter
                .persist_native_content_latch(&src_info, Some(latch))
                .await
                .unwrap();

            // (2a) Verbatim copy -> child inherits latch re-stamped with child lineage and Causes.
            let dst_id = format!("copy-dst-verbatim-{}", uuid::Uuid::new_v4());
            let dst_info = crate::session::info::Info {
                id: acp::SessionId::new(dst_id.clone()),
                cwd: "/tmp".into(),
            };
            adapter
                .copy_session_data(&src_info, &dst_info, CopySessionOptions::default())
                .await
                .unwrap();
            let child_latch = adapter
                .read_native_content_latch(&dst_info)
                .await
                .unwrap()
                .expect("N1 review: verbatim copy MUST preserve native_content_latch.json");
            assert_eq!(child_latch.lineage.as_deref(), Some(dst_id.as_str()));
            assert_eq!(child_latch.reason, NativeUnavailable::Fidelity);
            assert_eq!(
                child_latch.state,
                NativeContentLatchState::Causes(vec![cause])
            );

            // (2b) Transformed copy (`strip_reasoning = true`) -> child inherits latch promoted to Unknown.
            let dst2_id = format!("copy-dst-strip-{}", uuid::Uuid::new_v4());
            let dst2_info = crate::session::info::Info {
                id: acp::SessionId::new(dst2_id.clone()),
                cwd: "/tmp".into(),
            };
            let mut opts = CopySessionOptions::default();
            opts.strip_reasoning = true;
            adapter
                .copy_session_data(&src_info, &dst2_info, opts)
                .await
                .unwrap();
            let child2_latch = adapter
                .read_native_content_latch(&dst2_info)
                .await
                .unwrap()
                .expect("N1 review: transformed copy MUST preserve native_content_latch.json");
            assert_eq!(child2_latch.lineage.as_deref(), Some(dst2_id.as_str()));
            assert_eq!(child2_latch.reason, NativeUnavailable::Fidelity);
            assert_eq!(child2_latch.state, NativeContentLatchState::Unknown);
        });
    });
}

/// Review gaps4 JSONL + copy round-trip test:
/// Verifies `JsonlStorageAdapter` persists, reads back, and removes `ClearableCauses` /
/// `ClearableUnknown` sidecars on real files, and `copy_session_data` strips clearability to
/// non-clearable `Unknown` on in-place transformed copies (`strip_reasoning = true`).
#[test]
fn finding2_gaps4_review_clearable_sidecar_jsonl_roundtrip_remove_and_copy_strips_clearability() {
    use crate::session::storage::{CopySessionOptions, StorageAdapter};
    use xai_chat_state::persistence::native::{
        NATIVE_CONTENT_LATCH_SCHEMA_VERSION, NativeContentLatchCause, NativeContentLatchState,
        NativePersistedContentLatch, NativePersistedPriorCodexDigests, history_boundary,
    };
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

    super::length_salvage_tests::block_on_session(move || {
        super::length_salvage_tests::current_thread_local(async move {
            let root = tempfile::tempdir().unwrap();
            let adapter =
                crate::session::storage::jsonl::JsonlStorageAdapter::with_root(
                    root.path().to_path_buf(),
                );

            let src_id = format!("gaps4-src-{}", uuid::Uuid::new_v4());
            let src_info = crate::session::info::Info {
                id: acp::SessionId::new(src_id.clone()),
                cwd: "/tmp".into(),
            };
            let u_msg = ConversationItem::user("gaps4 clearable roundtrip");
            let a_msg = ConversationItem::assistant("gaps4 unchecked response");
            adapter
                .init_session(&src_info, crate::session::persistence::default_model_id())
                .await
                .unwrap();
            adapter
                .replace_chat_history(&src_info, &[u_msg, a_msg.clone()])
                .await
                .unwrap();

            let cause = NativeContentLatchCause {
                request: "req-gaps4-clearable".into(),
                lease: 1,
                turn: 1,
                item_digests: [history_boundary(std::slice::from_ref(&a_msg))
                    .unwrap()
                    .digest]
                .into_iter()
                .collect(),
                call_ids: Default::default(),
            };
            let clearable_causes = NativePersistedContentLatch {
                schema_version: NATIVE_CONTENT_LATCH_SCHEMA_VERSION,
                lineage: Some(src_id.clone()),
                reason: NativeUnavailable::Indeterminate,
                state: NativeContentLatchState::ClearableCauses(vec![cause.clone()]),
                prior_codex_digests: vec![NativePersistedPriorCodexDigests {
                    request: "req-gaps4-clearable".into(),
                    lease: 1,
                    turn: 1,
                    digests: ["prior-codex-1".to_owned()].into_iter().collect(),
                }],
            };

            // Persist + read back ClearableCauses on real JSONL files.
            adapter
                .persist_native_content_latch(&src_info, Some(clearable_causes.clone()))
                .await
                .unwrap();
            let loaded = adapter
                .read_native_content_latch(&src_info)
                .await
                .unwrap()
                .expect("ClearableCauses sidecar must round-trip on JSONL");
            assert_eq!(loaded, clearable_causes);

            // Verbatim copy preserves ClearableCauses with child lineage.
            let dst_id = format!("gaps4-dst-verbatim-{}", uuid::Uuid::new_v4());
            let dst_info = crate::session::info::Info {
                id: acp::SessionId::new(dst_id.clone()),
                cwd: "/tmp".into(),
            };
            adapter
                .copy_session_data(&src_info, &dst_info, CopySessionOptions::default())
                .await
                .unwrap();
            let child_verbatim = adapter
                .read_native_content_latch(&dst_info)
                .await
                .unwrap()
                .expect("verbatim copy must preserve ClearableCauses");
            assert_eq!(child_verbatim.lineage.as_deref(), Some(dst_id.as_str()));
            assert_eq!(child_verbatim.reason, NativeUnavailable::Indeterminate);
            assert_eq!(
                child_verbatim.state,
                NativeContentLatchState::ClearableCauses(vec![cause])
            );

            // Transformed copy (`strip_reasoning = true`) strips clearability -> non-clearable Unknown.
            let dst_tx_id = format!("gaps4-dst-transform-{}", uuid::Uuid::new_v4());
            let dst_tx_info = crate::session::info::Info {
                id: acp::SessionId::new(dst_tx_id.clone()),
                cwd: "/tmp".into(),
            };
            let mut opts = CopySessionOptions::default();
            opts.strip_reasoning = true;
            adapter
                .copy_session_data(&src_info, &dst_tx_info, opts)
                .await
                .unwrap();
            let child_transformed = adapter
                .read_native_content_latch(&dst_tx_info)
                .await
                .unwrap()
                .expect("transformed copy must persist non-clearable Unknown");
            assert_eq!(
                child_transformed.lineage.as_deref(),
                Some(dst_tx_id.as_str())
            );
            assert_eq!(child_transformed.reason, NativeUnavailable::Indeterminate);
            assert_eq!(child_transformed.state, NativeContentLatchState::Unknown);
            assert!(child_transformed.prior_codex_digests.is_empty());

            // Persist ClearableUnknown, verify round-trip, then remove with None.
            let clearable_unknown = NativePersistedContentLatch {
                schema_version: NATIVE_CONTENT_LATCH_SCHEMA_VERSION,
                lineage: Some(src_id.clone()),
                reason: NativeUnavailable::Indeterminate,
                state: NativeContentLatchState::ClearableUnknown,
                prior_codex_digests: Vec::new(),
            };
            adapter
                .persist_native_content_latch(&src_info, Some(clearable_unknown.clone()))
                .await
                .unwrap();
            assert_eq!(
                adapter.read_native_content_latch(&src_info).await.unwrap(),
                Some(clearable_unknown)
            );
            adapter
                .persist_native_content_latch(&src_info, None)
                .await
                .unwrap();
            assert_eq!(
                adapter.read_native_content_latch(&src_info).await.unwrap(),
                None
            );
        });
    });
}
