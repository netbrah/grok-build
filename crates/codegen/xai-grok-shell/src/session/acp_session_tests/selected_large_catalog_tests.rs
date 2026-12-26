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
