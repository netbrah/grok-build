//! Resume re-park of the `exit_plan_mode` approval and the mid-turn disconnect handling.
//!
//! On resume the shell re-issues the `x.ai/exit_plan_mode` reverse-request when `awaiting_plan_approval` was persisted.
//! That recreates a live waiter, so the pager's existing approve/revise/abandon path works unchanged.
//! These tests pin the reverse-request shape, when the awaiting bit is set and cleared, and the mid-turn disconnect path.
//! A graceful client disconnect must NOT auto-approve.

use super::support::*;
use super::*;

/// Build the typed approval response the pager would send back.
fn ext_response(outcome: &str) -> Arc<serde_json::value::RawValue> {
    serde_json::value::to_raw_value(&serde_json::json!({ "outcome": outcome }))
        .unwrap()
        .into()
}

/// Actor with both gateway and persistence receivers retained (the shared `build_actor` drops persistence).
async fn actor_with_channels() -> (
    std::sync::Arc<SessionActor>,
    tokio::sync::mpsc::UnboundedReceiver<xai_acp_lib::AcpClientMessage>,
    tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>,
) {
    let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let (actor, _ev) = create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
    (std::sync::Arc::new(actor), gateway_rx, persistence_rx)
}

/// Latest persisted `awaiting_plan_approval` value, or `None` if plan-mode state was never persisted.
fn last_persisted_awaiting(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>,
) -> Option<bool> {
    let mut last = None;
    while let Ok(msg) = rx.try_recv() {
        if let PersistenceMsg::PlanModeState(snapshot) = msg {
            last = Some(snapshot.awaiting_plan_approval);
        }
    }
    last
}

#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_issues_reverse_request_and_clears_flag() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;

            // Stand in for the pager: answer the exit_plan_mode reverse-request with "approved"; ack the fire-and-forget pending broadcasts
            let responder = tokio::task::spawn_local(async move {
                let mut seen_method = None;
                let mut seen_session = None;
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            seen_method = Some(args.request.method.to_string());
                            let req: serde_json::Value =
                                serde_json::from_str(args.request.params.get()).unwrap();
                            seen_session = req
                                .get("sessionId")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                            let _ = args
                                .response_tx
                                .send(Ok(acp::ExtResponse::new(ext_response("approved"))));
                            break;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
                (seen_method, seen_session)
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-resume"));
            let parsed = actor
                .request_plan_approval(&tool_call_id, Some("# Plan".into()))
                .await
                .expect("approval round-trip should succeed");

            assert_eq!(parsed.outcome, "approved");
            assert!(
                !actor.plan_mode.lock().is_awaiting_plan_approval(),
                "awaiting flag must clear once the approval is answered"
            );

            let (method, session_id) = responder.await.unwrap();
            assert_eq!(method.as_deref(), Some("x.ai/exit_plan_mode"));
            assert_eq!(
                session_id.as_deref(),
                Some("test-actor"),
                "reverse-request must carry a non-empty sessionId (design §5.4)"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_clears_flag_on_request_changes() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;

            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            let _ = args
                                .response_tx
                                .send(Ok(acp::ExtResponse::new(ext_response("cancelled"))));
                            break;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-resume-revise"));
            let parsed = actor
                .request_plan_approval(&tool_call_id, Some("# Plan".into()))
                .await
                .expect("approval round-trip should succeed");

            assert_eq!(parsed.outcome, "cancelled");
            // Request-changes leaves plan mode active but never strands the bit.
            assert!(!actor.plan_mode.lock().is_awaiting_plan_approval());
            responder.await.unwrap();
        })
        .await;
}

/// An unparseable approval response must fail CLOSED to `"cancelled"` (stay in plan mode), never fall open to `"approved"`.
#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_parse_fallback_fails_closed() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;

            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            // Garbage payload that does not deserialize to ExitPlanModeExtResponse.
                            let garbage: Arc<serde_json::value::RawValue> =
                                serde_json::value::to_raw_value(&serde_json::json!(
                                    "not-an-object"
                                ))
                                .unwrap()
                                .into();
                            let _ = args.response_tx.send(Ok(acp::ExtResponse::new(garbage)));
                            break;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-garbage"));
            let parsed = actor
                .request_plan_approval(&tool_call_id, Some("# Plan".into()))
                .await
                .expect("round-trip returns Ok even for a garbage payload");
            assert_eq!(parsed.outcome, "cancelled");
            responder.await.unwrap();
        })
        .await;
}

/// REAL park (not seeded): drive a genuine `exit_plan_mode` call through `prepare_tool_call` and simulate a client disconnect mid-approval.
/// The tool must NOT auto-execute and plan mode stays Active.
/// `awaiting_plan_approval=true` is PERSISTED (what would land in `plan_mode.json`) so a fresh resume re-parks.
#[tokio::test(flavor = "current_thread")]
async fn real_exit_plan_mode_disconnect_keeps_awaiting_persisted() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx, mut persistence_rx) = actor_with_channels().await;
            // Real enter/exit_plan_mode tools so prepare_tool_call parses a genuine call.
            *actor.agent.borrow_mut() = test_agent_with_plan_tools().await;
            // Plan mode Active with a real plan.md at the tracker path.
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("plan.md"), "# Plan\n- step 1\n").unwrap();
            {
                let mut tracker = actor.plan_mode.lock();
                *tracker =
                    crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                tracker.activate_from_tool();
            }

            // Pager receives the gate then disconnects (drops the request).
            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            drop(args); // No response, so the waiter sees "unable to receive response"
                            break;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let call = crate::sampling::types::ToolCallResponse {
                id: "call-exit".to_string(),
                kind: "function".to_string(),
                function: crate::sampling::types::ToolCallFunction::new("exit_plan_mode", "{}"),
            };
            let mut deferred = Vec::new();
            let outcome = actor
                .prepare_tool_call(call, &mut deferred, None)
                .await
                .expect("prepare_tool_call should not error");

            // Disconnect must NOT auto-approve: the tool is not prepared/executed.
            match outcome {
                Err(ToolLoop::Cancelled) => {}
                other => panic!("expected ToolLoop::Cancelled on disconnect, got {other:?}"),
            }
            assert!(
                actor.plan_mode.lock().is_active(),
                "plan mode must remain Active after a disconnect (no auto-approve)"
            );
            assert!(
                actor.plan_mode.lock().is_awaiting_plan_approval(),
                "awaiting flag must remain set after a disconnect"
            );
            assert_eq!(
                last_persisted_awaiting(&mut persistence_rx),
                Some(true),
                "plan_mode.json must persist awaiting_plan_approval=true after disconnect"
            );
            responder.await.unwrap();
        })
        .await;
}

/// Headless, no UI client wired: the reverse-request can't be delivered, so `exit_plan_mode` falls through and executes (original behavior).
/// The proof is `prepare_tool_call` returning a prepared call rather than Cancelled.
#[tokio::test(flavor = "current_thread")]
async fn real_exit_plan_mode_no_client_executes_tool() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, gateway_rx, _persistence_rx) = actor_with_channels().await;
            // Drop the gateway receiver: the reverse-request enqueue fails ("unable to send"), the headless branch
            drop(gateway_rx);
            *actor.agent.borrow_mut() = test_agent_with_plan_tools().await;
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("plan.md"), "# Plan\n- step 1\n").unwrap();
            {
                let mut tracker = actor.plan_mode.lock();
                *tracker =
                    crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                tracker.activate_from_tool();
            }

            let call = crate::sampling::types::ToolCallResponse {
                id: "call-exit-headless".to_string(),
                kind: "function".to_string(),
                function: crate::sampling::types::ToolCallFunction::new("exit_plan_mode", "{}"),
            };
            let mut deferred = Vec::new();
            let outcome = actor
                .prepare_tool_call(call, &mut deferred, None)
                .await
                .expect("prepare_tool_call should not error");
            // Headless: the tool is prepared (it will execute and exit plan mode).
            assert!(
                outcome.is_ok(),
                "headless exit_plan_mode should fall through to execute the tool"
            );
        })
        .await;
}

/// Quitting while the approval is parked (a disconnect) keeps `awaiting_plan_approval` set so the next resume re-parks the gate.
/// Not seeded: `request_plan_approval` sets the bit itself.
#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_keeps_flag_when_client_disconnects() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx, mut persistence_rx) = actor_with_channels().await;

            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            drop(args); // No response, so ext_method sees Err
                            break;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-resume-quit"));
            let result = actor
                .request_plan_approval(&tool_call_id, Some("# Plan".into()))
                .await;

            assert!(result.is_err(), "disconnect should surface as an error");
            assert!(
                actor.plan_mode.lock().is_awaiting_plan_approval(),
                "awaiting flag must survive a client disconnect"
            );
            assert_eq!(
                last_persisted_awaiting(&mut persistence_rx),
                Some(true),
                "the parked approval must be persisted as awaiting=true"
            );
            responder.await.unwrap();
        })
        .await;
}

/// Dropping the `request_plan_approval` future mid-await (the turn-cancel path) must clear the awaiting bit via `AwaitingApprovalGuard`.
#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_future_drop_clears_flag() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;

            // Pager receives the request but never answers (keeps the parked await pending) so we can drop the future while it is in flight
            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            // Hold the response sender open: never resolve.
                            std::mem::forget(args);
                            break;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-drop"));
            let mut fut =
                Box::pin(actor.request_plan_approval(&tool_call_id, Some("# Plan".into())));
            // Poll until the request is parked (awaiting flag set), then drop.
            tokio::select! {
                _ = &mut fut => panic!("request should still be parked (no answer)"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
            assert!(actor.plan_mode.lock().is_awaiting_plan_approval());
            drop(fut); // Turn cancelled, so the guard runs

            assert!(
                !actor.plan_mode.lock().is_awaiting_plan_approval(),
                "dropping the parked future must clear the awaiting bit"
            );
            responder.abort();
        })
        .await;
}

/// Resume with the flag set but no `plan.md` on disk: clear the bit and issue NO reverse-request.
#[tokio::test(flavor = "current_thread")]
async fn resume_no_plan_md_clears_flag_without_request() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx, _persistence_rx) = actor_with_channels().await;
            // Point the tracker at an empty dir (no plan.md) and set the flag
            let dir = tempfile::tempdir().unwrap();
            {
                let mut tracker = actor.plan_mode.lock();
                *tracker =
                    crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                tracker.activate_from_tool();
                tracker.set_awaiting_plan_approval(true);
            }

            let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
            actor.clone().resume_plan_approval(completion_tx).await;

            assert!(
                !actor.plan_mode.lock().is_awaiting_plan_approval(),
                "missing plan.md must clear the stuck awaiting bit"
            );
            assert!(
                gateway_rx.try_recv().is_err(),
                "no reverse-request should be sent when plan.md is missing"
            );
        })
        .await;
}

/// Dropping `request_plan_approval` mid-await (turn cancel) must cancel and settle the durable
/// Layer 4A `StepParked` frame so subsequent reconnects see ZERO ghost plan dialogs.
#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_future_drop_cancels_durable_park_without_ghost_reconnect() {
    use crate::session::persistence::store_actor::tests::test_store;
    use crate::session::script_replay_host::SessionScriptReplayHost;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (_home, handle, _chat, _dir) = test_store().await;
            let host = SessionScriptReplayHost::new(handle.tx.clone());
            let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (mut actor, _ev) =
                create_test_actor_ex(0, 256_000, 85, gateway_tx, handle.tx.clone()).await;
            actor.startup_hints.step_replay_host = Some(host.clone());
            let actor = std::sync::Arc::new(actor);

            let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
            let responder = tokio::task::spawn_local(async move {
                let mut parked_tx = Some(parked_tx);
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            if let Some(tx) = parked_tx.take() {
                                let _ = tx.send(args);
                            }
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-drop-durable"));
            let mut fut =
                Box::pin(actor.request_plan_approval(&tool_call_id, Some("# Plan".into())));
            let held_ext = tokio::select! {
                _ = &mut fut => panic!("request should still be parked"),
                ext = parked_rx => ext.unwrap(),
            };
            assert_eq!(host.parked_human_interactions().await.unwrap().len(), 1);

            // Abort/drop the future mid-await (simulating SessionCommand::Cancel).
            drop(fut);
            drop(held_ext);
            responder.abort();

            assert!(!actor.plan_mode.lock().is_awaiting_plan_approval());
            assert!(actor.pending_interactions.lock().unwrap().is_empty());
            assert!(
                host.parked_human_interactions().await.unwrap().is_empty(),
                "dropped plan approval must cancel and settle durable StepParked"
            );

            // Reconnect must emit ZERO ghost dialogs.
            let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
            actor.clone().resume_plan_approval(completion_tx).await;
            assert!(actor.pending_interactions.lock().unwrap().is_empty());
        })
        .await;
}

/// Concurrent attach while a CAS-parked plan approval is already being re-driven must NOT bypass
/// duplicate protection or mint extra `StepParked` frames, and a disconnect error during resume
/// must clean up `S1.interaction_id` from `pending_interactions` while keeping `S1` parked for
/// the next reconnect.
#[tokio::test(flavor = "current_thread")]
async fn resume_plan_approval_blocks_concurrent_attach_with_cas_park_and_cleans_up_on_disconnect() {
    use crate::session::persistence::store_actor::tests::test_store;
    use crate::session::script_replay_host::SessionScriptReplayHost;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (_home, handle, _chat, _dir) = test_store().await;
            let host = SessionScriptReplayHost::new(handle.tx.clone());
            let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (mut actor, _ev) =
                create_test_actor_ex(0, 256_000, 85, gateway_tx, handle.tx.clone()).await;
            actor.startup_hints.step_replay_host = Some(host.clone());
            let actor = std::sync::Arc::new(actor);

            // 1. Original turn parks `S1` and client disconnects (`Err`).
            let disconnect_responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            drop(args);
                            return gateway_rx;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
                gateway_rx
            });
            let orig_id = acp::ToolCallId::new(Arc::from("tc-plan-s1"));
            assert!(
                actor
                    .request_plan_approval(&orig_id, Some("# Plan S1".into()))
                    .await
                    .is_err()
            );
            let mut gateway_rx = disconnect_responder.await.unwrap();
            assert!(actor.pending_interactions.lock().unwrap().is_empty());
            assert_eq!(host.parked_human_interactions().await.unwrap().len(), 1);

            // 2. Client 1 attaches -> `resume_plan_approval` re-drives `S1`.
            let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
            let resume1 = tokio::task::spawn_local({
                let actor = actor.clone();
                let completion_tx = completion_tx.clone();
                async move {
                    actor.resume_plan_approval(completion_tx).await;
                }
            });

            // Wait for Client 1's `x.ai/exit_plan_mode` reverse-request and hold it open.
            let held_client1 = loop {
                match gateway_rx.recv().await.unwrap() {
                    xai_acp_lib::AcpClientMessage::ExtMethod(args) => break args,
                    xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    _ => {}
                }
            };
            let req1: serde_json::Value =
                serde_json::from_str(held_client1.request.params.get()).unwrap();
            assert_eq!(req1["toolCallId"], "tc-plan-s1");
            assert_eq!(
                host.parked_human_interactions().await.unwrap().len(),
                1,
                "re-driving S1 must not mint a duplicate StepParked frame S2"
            );

            // 3. While Client 1 is still deciding, Client 2 attaches concurrently.
            actor
                .clone()
                .resume_plan_approval(completion_tx.clone())
                .await;
            // Drain any notifications: there must be ZERO duplicate ExtMethod reverse-requests.
            while let Ok(msg) = gateway_rx.try_recv() {
                if let xai_acp_lib::AcpClientMessage::ExtMethod(dup) = msg {
                    panic!("concurrent attach must not emit duplicate ExtMethod: {dup:?}");
                }
            }
            assert_eq!(
                host.parked_human_interactions().await.unwrap().len(),
                1,
                "concurrent attach must not mint a third StepParked frame S3"
            );

            // 4. Client 1 disconnects without answering -> S1.interaction_id must be cleaned up
            //    from `pending_interactions`, while S1 remains parked in CAS.
            drop(held_client1);
            resume1.await.unwrap();
            assert!(
                actor.pending_interactions.lock().unwrap().is_empty(),
                "disconnect during resume must remove S1.interaction_id from pending_interactions"
            );
            assert!(actor.plan_mode.lock().is_awaiting_plan_approval());
            assert_eq!(host.parked_human_interactions().await.unwrap().len(), 1);

            // 5. Client 2 reconnects and approves -> settles S1 cleanly.
            let approve_responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            let _ = args
                                .response_tx
                                .send(Ok(acp::ExtResponse::new(ext_response("abandoned"))));
                            break;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });
            actor.clone().resume_plan_approval(completion_tx).await;
            approve_responder.await.unwrap();

            assert!(actor.pending_interactions.lock().unwrap().is_empty());
            assert!(!actor.plan_mode.lock().is_awaiting_plan_approval());
            assert!(
                host.parked_human_interactions().await.unwrap().is_empty(),
                "answering resumed plan approval must settle S1 in CAS"
            );
        })
        .await;
}

/// True concurrent attaches racing across async I/O on a legacy `plan.md` resume (empty CAS)
/// must be single-flighted so only ONE `x.ai/exit_plan_mode` reverse-request and ONE `StepParked`
/// frame are emitted.
#[tokio::test(flavor = "current_thread")]
async fn concurrent_resume_plan_approval_on_legacy_plan_md_is_single_flight() {
    use crate::session::persistence::store_actor::tests::test_store;
    use crate::session::script_replay_host::SessionScriptReplayHost;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (_home, handle, _chat, _dir) = test_store().await;
            let host = SessionScriptReplayHost::new(handle.tx.clone());
            let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (mut actor, _ev) =
                create_test_actor_ex(0, 256_000, 85, gateway_tx, handle.tx.clone()).await;
            actor.startup_hints.step_replay_host = Some(host.clone());
            let plan_path = actor.plan_mode.lock().plan_file_path().to_path_buf();
            std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
            std::fs::write(&plan_path, "# Legacy Plan").unwrap();
            actor.plan_mode.lock().set_awaiting_plan_approval(true);
            let actor = std::sync::Arc::new(actor);

            let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
            // Dispatch two concurrent attaches before either finishes async I/O.
            let resume1 = tokio::task::spawn_local({
                let actor = actor.clone();
                let completion_tx = completion_tx.clone();
                async move {
                    actor.resume_plan_approval(completion_tx).await;
                }
            });
            let resume2 = tokio::task::spawn_local({
                let actor = actor.clone();
                let completion_tx = completion_tx.clone();
                async move {
                    actor.resume_plan_approval(completion_tx).await;
                }
            });

            // Collect ExtMethod requests until one arrives, then give the racing task multiple
            // turns to run so any TOCTOU duplicate surfaces deterministically.
            let mut ext_requests = Vec::new();
            let first = loop {
                match gateway_rx.recv().await.unwrap() {
                    xai_acp_lib::AcpClientMessage::ExtMethod(args) => break args,
                    xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    _ => {}
                }
            };
            ext_requests.push(first);
            for _ in 0..10 {
                tokio::task::yield_now().await;
                while let Ok(msg) = gateway_rx.try_recv() {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => ext_requests.push(args),
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            }

            assert_eq!(
                ext_requests.len(),
                1,
                "concurrent legacy resume_plan_approval must emit exactly ONE ExtMethod"
            );
            assert_eq!(
                host.parked_human_interactions().await.unwrap().len(),
                1,
                "concurrent legacy resume_plan_approval must mint at most ONE StepParked"
            );

            // Answer the single live request and let both tasks finish cleanly.
            let _ = ext_requests
                .pop()
                .unwrap()
                .response_tx
                .send(Ok(acp::ExtResponse::new(ext_response("abandoned"))));
            resume1.await.unwrap();
            resume2.await.unwrap();
            assert!(actor.pending_interactions.lock().unwrap().is_empty());
            assert!(host.parked_human_interactions().await.unwrap().is_empty());
        })
        .await;
}

/// When a live `PlanApproval` dialog (`S1`) is already open and CAS also holds a stale extra
/// `PlanApproval` (`S2`) plus a non-plan `Permission` (`P1`), a concurrent attach must re-emit
/// `P1` while emitting ZERO duplicate `ExtMethod`s and ZERO phantom `PendingInteraction` or
/// `InteractionResolved` blips for `S2`.
/// Also covers multi-parked legacy sessions (`[S1, S2]`) cleaning up all keys on disconnect and
/// settling all parked plans on answer.
#[tokio::test(flavor = "current_thread")]
async fn resume_plan_approval_skips_phantom_blips_when_live_and_settles_multiple_legacy_parks() {
    use crate::session::pending_interaction::{PendingInteractionTarget, PendingKind};
    use crate::session::persistence::store_actor::tests::test_store;
    use crate::session::script_replay_host::SessionScriptReplayHost;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (_home, handle, _chat, _dir) = test_store().await;
            let host = SessionScriptReplayHost::new(handle.tx.clone());
            let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (mut actor, _ev) =
                create_test_actor_ex(0, 256_000, 85, gateway_tx, handle.tx.clone()).await;
            actor.startup_hints.step_replay_host = Some(host.clone());
            let actor = std::sync::Arc::new(actor);

            // Seed a stale legacy PlanApproval `S2` and a parked Permission `P1` directly in CAS
            // (using a detached registry so neither is live in `actor.pending_interactions`).
            let detached_reg = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
            let (detached_gw_tx, _detached_gw_rx) = tokio::sync::mpsc::unbounded_channel();
            let detached_target = PendingInteractionTarget::root(
                detached_reg,
                actor.session_info.id.clone(),
            )
            .with_optional_replay_host(Some(host.clone()));
            let s2_guard = detached_target
                .prepare("tc-plan-s2", PendingKind::PlanApproval)
                .park_and_arm(
                    crate::session::acp_session::GatewaySender::new(detached_gw_tx.clone()),
                    "tc-plan-s2",
                    None,
                    br#"{"sessionId":"s","toolCallId":"tc-plan-s2","planContent":"Legacy S2"}"#,
                )
                .await;
            let p1_guard = detached_target
                .prepare("perm-p1", PendingKind::Permission)
                .park_and_arm(
                    crate::session::acp_session::GatewaySender::new(detached_gw_tx),
                    "perm-p1",
                    None,
                    br#"{"tool":"bash"}"#,
                )
                .await;
            std::mem::forget(s2_guard);
            std::mem::forget(p1_guard);

            // Start a live mid-turn `request_plan_approval` (`S1`) and hold it open.
            let orig_id = acp::ToolCallId::new(Arc::from("tc-plan-s1"));
            let live_req = tokio::task::spawn_local({
                let actor = actor.clone();
                let orig_id = orig_id.clone();
                async move { actor.request_plan_approval(&orig_id, Some("# Live S1".into())).await }
            });
            let held_s1 = loop {
                match gateway_rx.recv().await.unwrap() {
                    xai_acp_lib::AcpClientMessage::ExtMethod(args) => break args,
                    xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    _ => {}
                }
            };
            // Drain any notifications produced by starting S1.
            while let Ok(msg) = gateway_rx.try_recv() {
                if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = msg {
                    let _ = args.response_tx.send(Ok(()));
                }
            }

            // Concurrent attach while S1 is live: must re-emit P1, emit ZERO ExtMethods, and emit
            // ZERO phantom PendingInteraction/InteractionResolved notifications for S2.
            let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
            actor
                .clone()
                .resume_plan_approval(completion_tx.clone())
                .await;

            let mut saw_p1_reemit = false;
            while let Ok(msg) = gateway_rx.try_recv() {
                match msg {
                    xai_acp_lib::AcpClientMessage::ExtMethod(dup) => {
                        panic!("live plan approval must block duplicate ExtMethod: {dup:?}");
                    }
                    xai_acp_lib::AcpClientMessage::ExtNotification(note) => {
                        let raw = note.params.get();
                        assert!(
                            !raw.contains("tc-plan-s2"),
                            "concurrent attach while live must not emit phantom S2 blip: {raw}"
                        );
                        if raw.contains("perm-p1") {
                            saw_p1_reemit = true;
                        }
                    }
                    xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    _ => {}
                }
            }
            assert!(saw_p1_reemit, "non-PlanApproval parked interaction P1 must still re-emit");

            // Now disconnect S1 so BOTH S1 and S2 remain parked in CAS (legacy double-park state).
            drop(held_s1);
            assert!(live_req.await.unwrap().is_err());
            assert!(
                !actor
                    .pending_interactions
                    .lock()
                    .unwrap()
                    .contains_key("tc-plan-s1")
            );
            assert!(
                !actor
                    .pending_interactions
                    .lock()
                    .unwrap()
                    .contains_key("tc-plan-s2")
            );

            // Reconnect on `[S1, S2]`: single-flight emits ONE ExtMethod; disconnect cleans up BOTH
            // S1 and S2 from `pending_interactions`.
            let resume_disconnect = tokio::task::spawn_local({
                let actor = actor.clone();
                let completion_tx = completion_tx.clone();
                async move {
                    actor.resume_plan_approval(completion_tx).await;
                }
            });
            let held_multi = loop {
                match gateway_rx.recv().await.unwrap() {
                    xai_acp_lib::AcpClientMessage::ExtMethod(args) => break args,
                    xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    _ => {}
                }
            };
            drop(held_multi);
            resume_disconnect.await.unwrap();
            {
                let map = actor.pending_interactions.lock().unwrap();
                assert!(!map.contains_key("tc-plan-s1"));
                assert!(!map.contains_key("tc-plan-s2"));
            }

            // Reconnect again and answer: BOTH S1 and S2 must settle cleanly in CAS.
            let answer_task = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        xai_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            let _ = args
                                .response_tx
                                .send(Ok(acp::ExtResponse::new(ext_response("abandoned"))));
                            break;
                        }
                        xai_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });
            actor.clone().resume_plan_approval(completion_tx).await;
            answer_task.await.unwrap();

            let remaining_plans: Vec<_> = host
                .parked_human_interactions()
                .await
                .unwrap()
                .into_iter()
                .filter(|p| {
                    p.kind == xai_grok_session_kernel::frame::PendingKind::PlanApproval
                })
                .collect();
            assert!(
                remaining_plans.is_empty(),
                "answering resumed plan approval must settle ALL legacy parked PlanApproval steps"
            );
        })
        .await;
}
