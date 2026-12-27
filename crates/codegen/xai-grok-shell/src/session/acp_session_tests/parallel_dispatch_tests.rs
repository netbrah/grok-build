//! Session dispatch, permission decisions, and incremental result delivery.

use super::*;

fn at<T>(xs: &[T], i: usize) -> &T {
    let Some(x) = xs.get(i) else {
        panic!("expected index {i}, len {}", xs.len());
    };
    x
}

use xai_grok_tools::implementations::grok_build::task::backend::SubagentBackend;
use xai_grok_tools::implementations::grok_build::task::types::{
    ActiveAgentMessageOutcome, ActiveAgentMessageRequest, SubagentCancelOutcome,
    SubagentDescribeOutcome, SubagentRequest, SubagentResult, SubagentSnapshot,
    SubagentValidateTypeOutcome,
};

struct FixedActiveMessageBackend {
    outcome: ActiveAgentMessageOutcome,
    wait_for_reply: Option<mpsc::UnboundedSender<oneshot::Sender<()>>>,
}

#[async_trait::async_trait]
impl SubagentBackend for FixedActiveMessageBackend {
    async fn spawn(
        &self,
        _: SubagentRequest,
        _: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<SubagentResult, xai_tool_runtime::ToolError> {
        Err(xai_tool_runtime::ToolError::custom(
            "unsupported",
            "spawn unsupported",
        ))
    }

    async fn query(&self, _: &str, _: bool, _: Option<u64>) -> Option<SubagentSnapshot> {
        None
    }

    async fn send_active_message(&self, _: ActiveAgentMessageRequest) -> ActiveAgentMessageOutcome {
        if let Some(wait) = &self.wait_for_reply {
            let (reply, received) = oneshot::channel();
            wait.send(reply).unwrap();
            received.await.unwrap();
        }
        self.outcome.clone()
    }

    async fn cancel(&self, _: &str) -> SubagentCancelOutcome {
        SubagentCancelOutcome::NotFound
    }

    async fn validate_type(&self, _: &str, _: &str) -> SubagentValidateTypeOutcome {
        SubagentValidateTypeOutcome::ValidationUnavailable
    }

    async fn describe_subagent_type(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
    ) -> SubagentDescribeOutcome {
        SubagentDescribeOutcome::Unavailable
    }
}

fn active_message_call(id: &str, text: &str) -> crate::sampling::types::ToolCallResponse {
    active_message_call_with_delivery(id, text, None)
}

fn active_message_call_with_delivery(
    id: &str,
    text: &str,
    delivery: Option<&str>,
) -> crate::sampling::types::ToolCallResponse {
    let mut arguments = serde_json::json!({ "subagent_id": "child", "text": text });
    if let Some(delivery) = delivery
        && let Some(obj) = arguments.as_object_mut()
    {
        obj.insert("delivery".into(), delivery.into());
    }
    crate::sampling::types::ToolCallResponse {
        id: id.to_owned(),
        kind: "function".to_owned(),
        function: crate::sampling::types::ToolCallFunction::new(
            "send_subagent_message",
            arguments.to_string(),
        ),
    }
}

fn unrelated_tool_call(id: &str) -> crate::sampling::types::ToolCallResponse {
    crate::sampling::types::ToolCallResponse {
        id: id.to_owned(),
        kind: "function".to_owned(),
        function: crate::sampling::types::ToolCallFunction::new(
            "todo_write",
            r#"{"todos":[{"id":"t1","content":"do","status":"completed"}]}"#,
        ),
    }
}

async fn execute_with_captured_active_message_events(
    actor: &SessionActor,
    call: crate::sampling::types::ToolCallResponse,
) -> Vec<crate::session::telemetry::ActiveAgentMessageEvent> {
    let (result, events) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        crate::session::telemetry::capture_product_events(
            actor.execute_tool_calls(vec![call], None),
        ),
    )
    .await
    .expect("generic tool completion must not hang");
    result.expect("generic tool completion must not error");
    events
}

fn active_message_event_names(
    events: &[crate::session::telemetry::ActiveAgentMessageEvent],
) -> Vec<&'static str> {
    events
        .iter()
        .map(|event| match event {
            crate::session::telemetry::ActiveAgentMessageEvent::Completed(_) => {
                "active_agent_message_completed"
            }
            crate::session::telemetry::ActiveAgentMessageEvent::LimitHit(_) => {
                "active_agent_message_limit_hit"
            }
            crate::session::telemetry::ActiveAgentMessageEvent::QuotaHit(_) => {
                "active_agent_message_quota_hit"
            }
            crate::session::telemetry::ActiveAgentMessageEvent::Settled(_) => {
                "active_agent_message_settled"
            }
        })
        .collect()
}

#[test]
fn active_message_outputs_distinguish_uncertain_from_proved_rejection() {
    use xai_grok_tools::implementations::grok_build::send_subagent_message::SendSubagentMessageOutput;
    use xai_grok_tools::types::output::ToolOutput;

    for (label, output, expected) in [
        (
            "uncertain",
            SendSubagentMessageOutput::AdmissionUncertain,
            "unconfirmed",
        ),
        (
            "deadline_rejected",
            SendSubagentMessageOutput::NotAcceptedBeforeDeadline,
            "error",
        ),
        (
            "channel_closed",
            SendSubagentMessageOutput::ChannelClosed,
            "error",
        ),
    ] {
        let output = ToolOutput::SendSubagentMessage(output);
        let result: Result<ToolRunResult, xai_tool_runtime::ToolError> = Ok(ToolRunResult {
            prompt_text: output.to_prompt_format(),
            output,
            effective_tool_name: None,
        });
        assert_eq!(
            super::tool_calls::tool_output_span_outcome(&result),
            expected,
            "{label}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn generic_tool_completion_chokepoint_has_exact_active_message_cardinality() {
    use xai_grok_tools::implementations::grok_build::task::backend::SubagentBackendResource;
    use xai_grok_tools::implementations::grok_build::task::types::{
        MAX_ACTIVE_AGENT_MESSAGE_BYTES, SubagentDepthCounter,
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) =
                tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            let actor =
                super::support::create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
            *actor.agent.borrow_mut() = super::support::test_agent_with_active_message_tool().await;
            bind_tools(&actor);
            actor
                .agent
                .borrow()
                .tool_bridge()
                .update_resource(SubagentDepthCounter(0))
                .await;

            for (id, text, outcome, expected) in [
                (
                    "accepted",
                    "follow up".to_owned(),
                    ActiveAgentMessageOutcome::Accepted {
                        message_id: "message-1".to_owned(),
                    },
                    vec!["active_agent_message_completed"],
                ),
                (
                    "admission-uncertain",
                    "follow up".to_owned(),
                    ActiveAgentMessageOutcome::AdmissionUncertain,
                    vec!["active_agent_message_completed"],
                ),
                (
                    "deadline-rejected",
                    "follow up".to_owned(),
                    ActiveAgentMessageOutcome::NotAcceptedBeforeDeadline,
                    vec!["active_agent_message_completed"],
                ),
                (
                    "channel-closed",
                    "follow up".to_owned(),
                    ActiveAgentMessageOutcome::ChannelClosed,
                    vec!["active_agent_message_completed"],
                ),
                (
                    "oversize",
                    "x".repeat(MAX_ACTIVE_AGENT_MESSAGE_BYTES + 1),
                    ActiveAgentMessageOutcome::Unsupported,
                    vec![
                        "active_agent_message_completed",
                        "active_agent_message_limit_hit",
                    ],
                ),
                (
                    "empty",
                    String::new(),
                    ActiveAgentMessageOutcome::Unsupported,
                    vec!["active_agent_message_completed"],
                ),
            ] {
                actor
                    .agent
                    .borrow()
                    .tool_bridge()
                    .update_resource(SubagentBackendResource(std::sync::Arc::new(
                        FixedActiveMessageBackend {
                            outcome,
                            wait_for_reply: None,
                        },
                    )))
                    .await;
                let events = execute_with_captured_active_message_events(
                    &actor,
                    active_message_call(id, &text),
                )
                .await;
                assert_eq!(active_message_event_names(&events), expected);
            }

            for (id, delivery, expected_operation) in [
                (
                    "queued",
                    "queue",
                    xai_grok_telemetry::events::ActiveAgentMessageOperation::Queue,
                ),
                (
                    "interjected",
                    "interject",
                    xai_grok_telemetry::events::ActiveAgentMessageOperation::Interject,
                ),
            ] {
                let events = execute_with_captured_active_message_events(
                    &actor,
                    active_message_call_with_delivery(id, "follow up", Some(delivery)),
                )
                .await;
                assert!(matches!(
                    events.as_slice(),
                    [
                        crate::session::telemetry::ActiveAgentMessageEvent::Completed(
                            xai_grok_telemetry::events::ActiveAgentMessageCompleted {
                                requested_operation,
                                ..
                            }
                        )
                    ] if *requested_operation == expected_operation
                ));
            }

            let events = execute_with_captured_active_message_events(
                &actor,
                unrelated_tool_call("unrelated"),
            )
            .await;
            assert!(events.is_empty());
        })
        .await;
}

fn bind_tools(actor: &SessionActor) {
    assert!(
        actor
            .workspace_ops
            .bind_local_session(
                &actor.session_id_string(),
                actor.tool_context.cwd.as_path().to_path_buf(),
                actor.tool_context.hunk_tracker_handle.clone(),
                actor.agent.borrow().tool_bridge().toolset(),
                None,
            )
            .unwrap()
    );
}

#[tokio::test]
async fn tool_calls_only_execute_resolved_permissions() {
    use xai_grok_workspace::permission::{PermissionCommand, PermissionResolution};
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut actor = support::plain_actor().await;
            *actor.agent.borrow_mut() =
                support::test_agent_with_tools(support::read_and_edit_toolset()).await;
            bind_tools(&actor);
            let gateway = GatewaySender::new(mpsc::unbounded_channel().0);
            support::install_permission_manager(&mut actor, false, gateway);
            let PermissionHandle::Actor { cmd_tx, .. } = &mut actor.permissions else {
                panic!("expected a permission actor");
            };
            let (tx, mut commands) = mpsc::unbounded_channel();
            *cmd_tx = tx;
            let root = tempfile::tempdir().unwrap();
            let calls = ["unresolved", "allowed", "rejected", "skipped"].map(|id| {
                let path = root.path().join(id);
                std::fs::write(&path, "a\n").unwrap();
                support::search_replace_call_at(id, path.to_str().unwrap())
            });
            let respond = async {
                for decision in [
                    Decision::Ask,
                    Decision::Allow,
                    Decision::Reject("stop".to_owned()),
                ] {
                    let Some(PermissionCommand::Request { respond_to, .. }) = commands.recv().await
                    else {
                        panic!("expected a permission request");
                    };
                    respond_to
                        .send(PermissionResolution {
                            decision,
                            event: None,
                        })
                        .unwrap();
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(actor.execute_tool_calls(calls.to_vec(), None), respond)
            })
            .await
            .expect("permission decisions must settle the whole batch");
            assert!(matches!(result, Ok(ToolLoop::PermissionReject { .. })));
            assert_eq!(
                std::fs::read_to_string(root.path().join("allowed")).unwrap(),
                "b\n"
            );
            for id in ["unresolved", "rejected", "skipped"] {
                assert_eq!(
                    std::fs::read_to_string(root.path().join(id)).unwrap(),
                    "a\n",
                    "{id}"
                );
            }
            assert!(
                support::tool_result_text(&actor, "unresolved")
                    .await
                    .contains("not executed")
            );
        })
        .await;
}

#[tokio::test]
async fn tool_dispatch_interrupted_wait_binds_only_the_retained_task() {
    use xai_grok_tools::implementations::grok_build::{BashTool, KillTaskTool, TaskOutputTool};
    use xai_grok_tools::registry::types::ToolConfig;

    tokio::task::LocalSet::new()
        .run_until(async {
            let actor = support::plain_actor().await;
            *actor.agent.borrow_mut() = support::test_agent_with_tools(vec![
                ToolConfig::for_tool::<BashTool>().with_param("enabled_background", true),
                ToolConfig::for_tool::<TaskOutputTool>(),
                ToolConfig::for_tool::<KillTaskTool>(),
            ])
            .await;
            bind_tools(&actor);
            actor
                .tool_context
                .blocking_wait_depth
                .note_interrupted_wait(vec!["retained".into()]);
            let authored = r#"{"task_ids":["retained","excluded"],"timeout_ms":10}"#;
            let mut call = unrelated_tool_call("retry-wait");
            call.function =
                crate::sampling::types::ToolCallFunction::new("get_task_output", authored);
            let Ok(prepared) = actor
                .prepare_tool_call(call, &mut Vec::new(), None)
                .await
                .unwrap()
            else {
                panic!("wait must reach approval");
            };
            assert_eq!(prepared.raw_arguments, authored);
            assert_eq!(
                prepared.execution_arguments(),
                &serde_json::json!({"task_ids": ["retained"], "timeout_ms": 10})
            );
            assert_eq!(
                prepared.hook_arguments().as_ref(),
                prepared.execution_arguments()
            );
            let result = super::tool_dispatch::dispatch_tool(
                &actor.workspace_ops,
                &prepared,
                &actor.session_id_string(),
            )
            .await
            .unwrap();
            assert!(result.prompt_text.contains("Task retained not found"));
            assert!(!result.prompt_text.contains("excluded"));
        })
        .await;
}

async fn abort_when_writer_queues(actor: &SessionActor, lock: &tokio::sync::RwLock<()>) {
    // The test holds a reader. Tokio stops admitting readers once a writer queues.
    while lock.try_read().is_ok() {
        tokio::task::yield_now().await;
    }
    actor
        .state
        .lock()
        .await
        .running_task
        .as_ref()
        .unwrap()
        .abort();
}

#[tokio::test]
async fn tool_dispatch_turn_abort_cancels_approved_edit_before_workspace_release() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let actor = support::plain_actor().await;
            *actor.agent.borrow_mut() =
                support::test_agent_with_tools(support::read_and_edit_toolset()).await;
            bind_tools(&actor);
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("edit.txt");
            std::fs::write(&path, "a\n").unwrap();
            let call = |id| support::search_replace_call_at(id, path.to_str().unwrap());
            let lock = actor
                .workspace_ops
                .workspace_handle()
                .unwrap()
                .tool_dispatch_lock();
            let held = lock.read().await;
            actor.state.lock().await.running_task = Some(support::running_task_stub("first"));
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    actor.execute_tool_calls(vec![call("blocked")], None),
                    abort_when_writer_queues(&actor, &lock),
                )
            })
            .await
            .expect("a cancelled call must finish while the lock is held");
            assert!(matches!(result, Ok(ToolLoop::Cancelled)));
            drop(held);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\n");
            actor.state.lock().await.running_task = Some(support::running_task_stub("next"));
            let next = tokio::time::timeout(
                Duration::from_secs(5),
                actor.execute_tool_calls(vec![call("next")], None),
            )
            .await
            .expect("the cancelled writer must leave the queue")
            .unwrap();
            assert!(matches!(next, ToolLoop::Continue));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "b\n");
        })
        .await;
}

#[tokio::test]
async fn tool_dispatch_direct_bash_wait_is_cancellable() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _gateway) = support::build_actor().await;
            actor.state.lock().await.running_task = Some(support::running_task_stub("bash"));
            let lock = actor
                .workspace_ops
                .workspace_handle()
                .unwrap()
                .tool_dispatch_lock();
            let _held = lock.read().await;
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    actor.handle_direct_bash_command("bash", "echo queued".to_owned(), &[]),
                    abort_when_writer_queues(&actor, &lock),
                )
            })
            .await
            .expect("direct bash must stop while queued");
            assert_eq!(result.unwrap().stop_reason, acp::StopReason::Cancelled);
        })
        .await;
}

#[tokio::test]
async fn tool_dispatch_publishes_sibling_write_while_subagent_reply_is_pending() {
    use xai_grok_tools::implementations::grok_build::task::backend::SubagentBackendResource;
    use xai_grok_tools::implementations::grok_build::task::types::SubagentDepthCounter;

    tokio::task::LocalSet::new()
        .run_until(async {
            let actor = support::plain_actor().await;
            *actor.agent.borrow_mut() = support::test_agent_with_active_message_tool().await;
            bind_tools(&actor);
            let (requests, mut pending) = mpsc::unbounded_channel();
            let bridge = actor.tool_bridge_handle();
            bridge.update_resource(SubagentDepthCounter(0)).await;
            bridge
                .update_resource(SubagentBackendResource(Arc::new(
                    FixedActiveMessageBackend {
                        outcome: ActiveAgentMessageOutcome::Accepted {
                            message_id: "reply".into(),
                        },
                        wait_for_reply: Some(requests),
                    },
                )))
                .await;
            let calls = vec![
                active_message_call("parked", "hello"),
                unrelated_tool_call("todo"),
            ];
            let reply = async {
                let release = pending.recv().await.unwrap();
                loop {
                    let conversation = actor.chat_state_handle.get_conversation().await;
                    if let Some(result) = conversation.iter().find_map(|item| match item {
                        ConversationItem::ToolResult(result) => Some(result),
                        _ => None,
                    }) {
                        assert_eq!(result.tool_call_id, "todo");
                        assert!(result.content.to_string().contains("[completed] t1: do"));
                        release.send(()).unwrap();
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(actor.execute_tool_calls(calls, None), reply)
            })
            .await
            .expect("a pending subagent reply must not block a writer or its postflight");
            assert!(matches!(result, Ok(ToolLoop::Continue)));
            assert!(!support::tool_result_text(&actor, "parked").await.is_empty());
        })
        .await;
}

/// Regression: skill-discovery reminders must land after all tool results, not mid-batch.
#[test]
fn test_skill_discovery_deferred_during_parallel_batch() {
    use xai_grok_sampling_types::{ConversationItem, SyntheticReason};

    let mut conversation = vec![ConversationItem::assistant("I'll call 3 tools.")];
    let mut deferred_followups: Vec<ConversationItem> = Vec::new();

    for (i, id) in ["call_1", "call_2", "call_3"].iter().enumerate() {
        conversation.push(ConversationItem::tool_result(
            *id,
            format!("result for {id}"),
        ));
        if i == 0 {
            // Image followup from handle_bridge_tool_success
            deferred_followups.push(ConversationItem::user("[Image content]"));
            // Skill discovery fires after tool 1; it must be deferred, not pushed immediately
            deferred_followups.push(ConversationItem::system_reminder(
                "<system-reminder>\nNew skills discovered\n</system-reminder>",
            ));
        }
    }
    conversation.extend(deferred_followups);

    // 1 assistant + 3 tool_result + 2 deferred user messages
    assert_eq!(conversation.len(), 6);
    assert!(matches!(
        at(&conversation, 0),
        ConversationItem::Assistant(_)
    ));
    assert!(matches!(
        at(&conversation, 1),
        ConversationItem::ToolResult(_)
    ));
    assert!(matches!(
        at(&conversation, 2),
        ConversationItem::ToolResult(_)
    ));
    assert!(matches!(
        at(&conversation, 3),
        ConversationItem::ToolResult(_)
    ));
    assert!(matches!(at(&conversation, 4), ConversationItem::User(_)));
    assert!(
        matches!(at(&conversation, 5), ConversationItem::User(u) if u.synthetic_reason == SyntheticReason::SystemReminder)
    );
}
