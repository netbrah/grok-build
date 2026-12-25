//! Offline worker lifecycle over a real ACP connection and a loopback model.
#![cfg(all(unix, feature = "test-support"))]
mod acp_harness;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use acp_harness::{
    RPC_TIMEOUT, RecordingClient, connect_and_auth_live, loopback_config, prompt_turn,
    run_agent_test,
};
use agent_client_protocol::{self as acp, Agent as _};
use serde_json::{Value, json};
use tokio::time::timeout;
use xai_grok_shell::session::{info::Info, persistence::session_dir};
use xai_grok_test_support::{
    Conversation, MockInferenceServer, MockToolCall, ScriptViolation, Tool,
};

fn observer_meta() -> Option<acp::Meta> {
    json!({
        "modelId": "test-model",
        "x.ai/hooks": {
            "taskCreated": [{"hookCallbackIds": ["created"]}],
            "teammate_idle": [{"hookCallbackIds": ["idle"]}],
            "TaskCompleted": [{"hookCallbackIds": ["completed"]}]
        }
    })
    .as_object()
    .cloned()
}

async fn open(
    cwd: &Path,
    server: &MockInferenceServer,
    client: &RecordingClient,
) -> (acp::ClientSideConnection, acp::SessionId) {
    let (conn, _) =
        connect_and_auth_live(client.clone(), "worker-test", loopback_config(server)).await;
    let session = timeout(
        RPC_TIMEOUT,
        conn.new_session(acp::NewSessionRequest::new(cwd.to_path_buf()).meta(observer_meta())),
    )
    .await
    .unwrap()
    .unwrap();
    (conn, session.session_id)
}

async fn close(conn: &acp::ClientSideConnection, id: &acp::SessionId) {
    timeout(
        RPC_TIMEOUT,
        conn.close_session(acp::CloseSessionRequest::new(id.clone())),
    )
    .await
    .unwrap()
    .unwrap();
}

fn worker_dir(cwd: &Path, id: &str) -> PathBuf {
    session_dir(&Info {
        id: acp::SessionId::new(id.to_owned()),
        cwd: cwd.to_string_lossy().into_owned(),
    })
}

fn worker(id: &str, role: &str, prompt: &str) -> MockToolCall {
    MockToolCall::new(
        Tool::Task,
        json!({
            "task_id": id,
            "subagent_type": role,
            "description": "Check one file",
            "prompt": prompt,
            "background": false,
            "group": "review",
            "timeLimit": 60000
        }),
    )
}

fn assert_completed(events: &[Value], parent: &acp::SessionId, child: &str, tier: u8) {
    assert_eq!(events.len(), 3, "{events:?}");
    let mut seen = HashSet::new();
    for (event, callback) in events.iter().zip(["created", "idle", "completed"]) {
        assert_eq!(event["hookCallbackId"], callback);
        assert_eq!(event["parentSessionId"], parent.0.as_ref());
        assert_eq!(event["spawnerSessionId"], parent.0.as_ref());
        assert_eq!(event["subagentId"], child);
        assert_eq!(event["tier"], tier);
        assert_eq!(event["group"], "review");
        assert!(event["attemptId"].is_string());
        assert_eq!(event["attemptId"], events[0]["attemptId"]);
        assert!(seen.insert(event["deliveryId"].as_str().unwrap()));
    }
    assert_eq!(events[1]["idleEpoch"], 1);
    assert_eq!(events[2]["rank"], 0);
    assert_eq!(events[2]["outcome"], "completed");
    assert!(events[2]["usage"]["totalTokensUsed"].is_number());
    assert!(events[2].get("output").is_none());
}

#[test]
fn stateless_readers_emit_one_lifecycle_without_child_sessions() {
    run_agent_test(|cwd, server| async move {
        let client = RecordingClient::default();
        let (conn, id) = open(&cwd, &server, &client).await;
        let explore = uuid::Uuid::now_v7().to_string();
        let plan = uuid::Uuid::now_v7().to_string();
        server.set_conversations([
            Conversation::nth(1)
                .calls([
                    worker(&explore, "explore", "Look for a README").result_contains("found it"),
                    worker(&plan, "plan", "Suggest an edit").result_contains("add an example"),
                ])
                .reply("review done"),
            Conversation::nth(2).reply("found it"),
            Conversation::nth(3).reply("add an example"),
        ]);
        prompt_turn(&conn, &id, "Start two independent reviews").await;
        server.assert_no_script_violations();
        let events = client.wait_for_worker_hooks(6).await;
        assert_completed(&events[..3], &id, &explore, 1);
        assert_completed(&events[3..], &id, &plan, 1);
        assert_ne!(events[0]["attemptId"], events[3]["attemptId"]);
        close(&conn, &id).await;
        for reader in [&explore, &plan] {
            assert!(!worker_dir(&cwd, reader).exists());
        }
    });
}

#[test]
fn resuming_a_durable_worker_forks_context_with_a_new_identity() {
    run_agent_test(|cwd, server| async move {
        let client = RecordingClient::default();
        let (conn, id) = open(&cwd, &server, &client).await;
        let source = uuid::Uuid::now_v7().to_string();
        let fork = uuid::Uuid::now_v7().to_string();
        let resume = MockToolCall::new(
            Tool::Task,
            json!({
                "task_id": fork,
                "subagent_type": "general-purpose",
                "resume_from": source,
                "description": "Continue the file review",
                "prompt": "Propose a fix for the reported issue",
                "background": false,
                "group": "review"
            }),
        );
        server.set_conversations([Conversation::nth(1)
            .calls([
                worker(&source, "general-purpose", "Report a file issue")
                    .result_contains("missing footer"),
                resume.result_contains("fixed footer"),
            ])
            .reply("review done")]);
        // The mock groups requests by their opening messages on a wire
        // without session ids. A fork can share its source's opening.
        server.set_agent_turns(["missing footer".into(), "fixed footer".into()]);
        prompt_turn(&conn, &id, "Review and fix the footer").await;
        server.assert_no_script_violations();
        let events = client.wait_for_worker_hooks(6).await;
        assert_completed(&events[..3], &id, &source, 2);
        assert_completed(&events[3..], &id, &fork, 2);
        assert_ne!(events[0]["attemptId"], events[3]["attemptId"]);
        assert!(server.conversations().iter().any(|conversation| {
            conversation.last_reply().as_deref() == Some("missing footer")
        }));
        close(&conn, &id).await;
        drop(conn);
        assert!(worker_dir(&cwd, &source).exists());
        assert!(worker_dir(&cwd, &fork).exists());

        // A second parent actor restores the recorded receipts. Both observers
        // already acknowledged these completions before the first close.
        assert!(server.finish_scripts().is_empty());
        let (conn, _) =
            connect_and_auth_live(client.clone(), "worker-test", loopback_config(&server)).await;
        timeout(
            RPC_TIMEOUT,
            conn.resume_session(
                acp::ResumeSessionRequest::new(id.clone(), cwd.clone()).meta(observer_meta()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        server.set_response("resumed");
        prompt_turn(&conn, &id, "Summarize the previous turn").await;
        close(&conn, &id).await;
        assert_eq!(client.wait_for_worker_hooks(6).await, events);
    });
}

#[test]
fn cancellation_during_child_inference_settles_before_parent_close() {
    run_agent_test(|cwd, server| async move {
        let client = RecordingClient::default();
        let (conn, id) = open(&cwd, &server, &client).await;
        let child = uuid::Uuid::now_v7().to_string();
        let hold = server.arm_scripted_park();
        server.set_conversations([
            Conversation::nth(1)
                .calls([worker(&child, "general-purpose", "Inspect a file")])
                .reply("unexpected parent continuation"),
            Conversation::nth(2).hold_for(hold).reply("late reply"),
        ]);
        let request = acp::PromptRequest::new(id.clone(), vec!["Review this file".into()]);
        let result = timeout(RPC_TIMEOUT, async {
            let prompt = conn.prompt(request);
            tokio::pin!(prompt);
            tokio::select! {
                _ = server.wait_until_scripted_park(hold) => {}
                result = &mut prompt => {
                    server.assert_no_script_violations();
                    panic!("parent finished before the child reached inference: {result:?}");
                }
            }
            assert_eq!(
                client.wait_for_worker_hooks(1).await[0]["subagentId"],
                child
            );
            conn.cancel(acp::CancelNotification::new(id.clone()))
                .await
                .unwrap();
            prompt.await
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap().stop_reason, acp::StopReason::Cancelled);
        let events = client.wait_for_worker_hooks(2).await;
        server.release_scripted_park(hold);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1]["subagentId"], child);
        assert_eq!(events[1]["outcome"], "cancelled");
        assert_eq!(events[1]["rank"], 2);
        close(&conn, &id).await;
        let violations = server.finish_scripts();
        assert!(
            matches!(
                violations.as_slice(),
                [ScriptViolation::Unfinished {
                    conversation: 1,
                    replies_served: 0,
                    ..
                }]
            ),
            "only the interrupted parent's pending reply should be outstanding, saw {violations:?}"
        );
    });
}
