//! Native (named) v2 agent test cluster.
//!
//! Provenance: re-expressed from open-grok@240c99c9
//! `crates/codegen/xai-grok-tools/src/implementations/grok_build/task/native_tests.rs`.
//!
//! Adaptations vs source (spec D-9 + WT channel shape):
//! - `ChannelBackend::spawn` is two-arg in the WT, so every source
//!   `spawn(request)` call passes `None` for `registered_tx`.
//! - The registry-reload test drops `reasoning_effort` from the persisted
//!   `NativeAgentRecord` and its `Some("high")` assertion: the WT v2 record
//!   and reuse path do not carry `reasoning_effort`/`service_tier` (D-9).

use super::*;

fn named_request(id: &str, name: &str) -> SubagentRequest {
    let mut request = request(id, true);
    request.runtime_overrides.native_agent = Some(NativeAgentSpawn {
        task_name: name.into(),
        ..Default::default()
    });
    request
}

fn native_message(
    identity: &AgentMailboxIdentity,
    target: &str,
    body: &str,
    followup: bool,
) -> AgentMailboxMessage {
    let mut message = mailbox_message(&uuid::Uuid::now_v7().to_string(), identity, target, body);
    message.kind = if followup {
        AgentMailboxMessageKind::NativeFollowup
    } else {
        AgentMailboxMessageKind::NativeMessage
    };
    message.native = Some(NativeAgentMessage {
        author: String::new(),
        recipient: String::new(),
        encrypted: true,
        trigger_prompt_id: Some("new-prompt".into()),
    });
    message
}

// Provenance: open-grok@240c99c9 task/native_tests.rs:34 (spawn/names-unique).
// ADAPTATION: `spawn(request, None)` two-arg WT channel.
#[tokio::test]
async fn native_spawn_acknowledges_before_completion_and_names_are_unique() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        harness.backend.spawn(named_request("native-worker", "worker"), None),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.success && result.backgrounded);
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();
    let duplicate = harness
        .backend
        .spawn(named_request("duplicate-worker", "worker"), None)
        .await
        .unwrap();
    assert!(!duplicate.success);
    let root = mailbox_identity("parent", "parent");
    let roster = harness
        .backend
        .native_agent(
            root,
            NativeAgentOperation::List {
                path_prefix: Some("/root/worker".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(roster["agents"].as_array().unwrap().len(), 1);
    assert_eq!(roster["agents"][0]["task_name"], "/root/worker");
    assert_eq!(roster["agents"][0]["status"], "running");
    for name in ["root", "", "../escape", "MixedCase"] {
        assert!(
            !harness
                .backend
                .spawn(named_request(&uuid::Uuid::now_v7().to_string(), name), None)
                .await
                .unwrap()
                .success
        );
    }
    harness.actor.abort();
}

// Provenance: open-grok@240c99c9 task/native_tests.rs:82 (followup-reuse).
// ADAPTATION: `spawn(request, None)` two-arg WT channel.
#[tokio::test]
async fn native_followup_reuses_named_context_and_passive_mail_does_not_wake() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let mut original = named_request("native-worker", "worker");
    original.runtime_overrides.model = Some("saved-model".into());
    original.cwd = Some("/saved/working-directory".into());
    harness.backend.spawn(original, None).await.unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();
    let _ = harness.finish.send(());
    harness
        .backend
        .query("native-worker", true, Some(1_000))
        .await
        .unwrap();
    let root = mailbox_identity("parent", "parent");
    let message = native_message(&root, "/root/worker", "queued opaque content", false);
    harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message,
            },
        )
        .await
        .unwrap();
    assert!(harness.requests.try_recv().is_err());
    let message = native_message(&root, "/root/worker", "next opaque task", true);
    harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message,
            },
        )
        .await
        .unwrap();
    let resumed = harness.requests.recv().await.unwrap();
    assert_eq!(resumed.resume_from.as_deref(), Some("native-worker"));
    assert_eq!(resumed.parent_session_id, "parent");
    assert_eq!(resumed.parent_prompt_id.as_deref(), Some("new-prompt"));
    assert_eq!(
        resumed.runtime_overrides.model.as_deref(),
        Some("saved-model")
    );
    assert_eq!(resumed.cwd.as_deref(), Some("/saved/working-directory"));
    assert_eq!(resumed.subagent_type, "explore");
    assert_ne!(resumed.id, "native-worker");
    harness.started.recv().await.unwrap();
    for expected in ["queued opaque content", "next opaque task"] {
        let delivered = harness.followups.recv().await.unwrap();
        assert_eq!(delivered.body, expected);
        assert_eq!(delivered.kind, AgentMailboxMessageKind::NativeMessage);
        assert_eq!(delivered.native.unwrap().recipient, "/root/worker");
    }
    let roster = harness
        .backend
        .native_agent(
            root,
            NativeAgentOperation::List {
                path_prefix: Some("/root/worker".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(roster["agents"].as_array().unwrap().len(), 1);
    assert_eq!(roster["agents"][0]["agent_id"], resumed.id);
    harness.actor.abort();
}

// Provenance: open-grok@240c99c9 task/native_tests.rs:156 (wait-activity).
// ADAPTATION: `spawn(request, None)` two-arg WT channel.
#[tokio::test]
async fn native_wait_reports_activity_without_consuming_message_content() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    harness
        .backend
        .spawn(named_request("native-worker", "worker"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();
    let root = mailbox_identity("parent", "parent");
    let child = mailbox_identity("parent", "native-worker");
    let message = native_message(&child, "/root", "private opaque payload", false);
    harness
        .backend
        .native_agent(
            child,
            NativeAgentOperation::Message {
                target: "/root".into(),
                message,
            },
        )
        .await
        .unwrap();
    let result = harness
        .backend
        .native_agent(root.clone(), NativeAgentOperation::Wait { timeout_ms: 0 })
        .await
        .unwrap();
    assert_eq!(result["updates"], serde_json::json!(["/root/worker"]));
    assert!(!result.to_string().contains("private opaque payload"));
    assert_eq!(
        harness.followups.recv().await.unwrap().body,
        "private opaque payload"
    );
    let result = harness
        .backend
        .native_agent(root.clone(), NativeAgentOperation::Wait { timeout_ms: 0 })
        .await
        .unwrap();
    assert_eq!(result["timed_out"], true);
    let _ = harness.finish.send(());
    harness
        .backend
        .query("native-worker", true, Some(1_000))
        .await
        .unwrap();
    let result = harness
        .backend
        .native_agent(root, NativeAgentOperation::Wait { timeout_ms: 0 })
        .await
        .unwrap();
    assert_eq!(result["updates"], serde_json::json!(["/root/worker"]));
    harness.actor.abort();
}

// Provenance: open-grok@240c99c9 task/native_tests.rs:212 (interrupt).
// ADAPTATION: `spawn(request, None)` two-arg WT channel.
#[tokio::test]
async fn native_interrupt_preserves_agent_and_enforces_team_and_self_boundaries() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    harness
        .backend
        .spawn(named_request("native-worker", "worker"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();
    let root = mailbox_identity("parent", "parent");
    let result = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Interrupt {
                target: "/root/worker".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(result["previous_status"], "running");
    assert_eq!(
        harness
            .interruptions
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert!(matches!(
        harness
            .backend
            .query("native-worker", false, None)
            .await
            .unwrap()
            .status,
        SubagentSnapshotStatus::Running { .. }
    ));
    for (identity, target) in [
        (root.clone(), "/root"),
        (mailbox_identity("parent", "native-worker"), "/root/worker"),
        (mailbox_identity("foreign", "foreign"), "native-worker"),
    ] {
        assert!(
            harness
                .backend
                .native_agent(
                    identity,
                    NativeAgentOperation::Interrupt {
                        target: target.into()
                    }
                )
                .await
                .is_err()
        );
    }
    let bound = ChannelBackend::for_session(harness.backend.sender(), "different-caller");
    assert!(
        bound
            .native_agent(
                mailbox_identity("parent", "parent"),
                NativeAgentOperation::List { path_prefix: None }
            )
            .await
            .is_err()
    );
    assert_eq!(
        harness
            .interruptions
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    harness.actor.abort();
}

// Provenance: open-grok@240c99c9 task/native_tests.rs:286 (registry-reload).
// ADAPTATION: `spawn(request, None)` two-arg WT channel; the persisted record
// and its `reasoning_effort` assertion are dropped (spec D-9 — the WT v2
// record/reuse path carries no `reasoning_effort`/`service_tier`).
#[tokio::test]
async fn native_registry_reloads_names_and_resumes_through_the_original_owner() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let source_id = uuid::Uuid::now_v7().to_string();
    harness.registry.lock().unwrap().insert(
        "parent".into(),
        vec![NativeAgentRecord {
            task_name: "/root/worker".into(),
            agent_id: source_id.clone(),
            agent_type: "explore".into(),
            model: Some("saved-model".into()),
            cwd: None,
            mailbox: Vec::new(),
        }],
    );
    let root = mailbox_identity("parent", "parent");
    let roster = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::List { path_prefix: None },
        )
        .await
        .unwrap();
    assert!(
        roster["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent["task_name"] == "/root/worker" && agent["status"] == "unloaded")
    );
    let message = native_message(&root, "/root/worker", "opaque resumed task", true);
    harness
        .backend
        .native_agent(
            root,
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message,
            },
        )
        .await
        .unwrap();
    let resumed = harness.requests.recv().await.unwrap();
    assert_eq!(resumed.parent_session_id, "parent");
    assert_eq!(resumed.resume_from.as_deref(), Some(source_id.as_str()));
    assert_eq!(
        resumed.runtime_overrides.model.as_deref(),
        Some("saved-model")
    );
    assert_eq!(
        resumed.runtime_overrides.native_agent.unwrap().task_name,
        "/root/worker"
    );
    harness.actor.abort();
}


// Q6 (item 9, MA-2.4, binding (c)): followup reuse never accumulates depth
// — a reused named agent can be reused AGAIN after its second completion;
// the registry keeps one entry and the child stays root-parented. The
// coordinator's reuse path (fresh handle_spawn + fresh UUIDv7 +
// `resume_from`) carries no depth state (OG
// coordinator/native.rs:415/:433 no-depth-bump). WT-native (the source's
// reuse test covered a single reuse).
#[tokio::test]
async fn native_followup_reuse_never_accumulates_depth() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let mut original = named_request("native-worker", "worker");
    original.runtime_overrides.model = Some("saved-model".into());
    harness.backend.spawn(original, None).await.unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();
    let root = mailbox_identity("parent", "parent");
    // First completion.
    let _ = harness.finish.send(());
    harness
        .backend
        .query("native-worker", true, Some(1_000))
        .await
        .unwrap();
    // Reuse #1.
    let message = native_message(&root, "/root/worker", "second task", true);
    harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message,
            },
        )
        .await
        .unwrap();
    let resumed1 = harness.requests.recv().await.unwrap();
    assert_eq!(resumed1.resume_from.as_deref(), Some("native-worker"));
    assert_eq!(resumed1.parent_session_id, "parent");
    harness.started.recv().await.unwrap();
    let _ = harness.followups.recv().await.unwrap();
    // Second completion.
    let _ = harness.finish.send(());
    harness
        .backend
        .query(resumed1.id.as_str(), true, Some(1_000))
        .await
        .unwrap();
    // Reuse #2 — still allowed; the reuse path never accumulates depth.
    let message = native_message(&root, "/root/worker", "third task", true);
    harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message,
            },
        )
        .await
        .unwrap();
    let resumed2 = harness.requests.recv().await.unwrap();
    assert_eq!(resumed2.resume_from.as_deref(), Some(resumed1.id.as_str()));
    assert_eq!(resumed2.parent_session_id, "parent");
    assert_ne!(resumed2.id, resumed1.id, "each reuse mints a fresh agent id");
    harness.started.recv().await.unwrap();
    let _ = harness.followups.recv().await.unwrap();
    // One registry entry, pointing at the latest incarnation.
    let roster = harness
        .backend
        .native_agent(
            root,
            NativeAgentOperation::List {
                path_prefix: Some("/root/worker".into()),
            },
        )
        .await
        .unwrap();
    let agents = roster["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 1, "reuses must not accumulate registry entries");
    assert_eq!(agents[0]["agent_id"], resumed2.id);
    harness.actor.abort();
}

#[tokio::test]
async fn nested_native_spawn_propagates_depth_and_routes_completion_to_spawner() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    harness
        .backend
        .spawn(named_request("lead-worker", "lead"), None)
        .await
        .unwrap();
    let depth1 = harness.requests.recv().await.unwrap();
    assert_eq!(depth1.runtime_overrides.spawn_depth, Some(1));
    harness.started.recv().await.unwrap();

    // Depth-1 native child spawns depth-2 native grandchild.
    let mut grandchild = named_request("sub-worker", "sub");
    grandchild.parent_session_id = "lead-worker".into();
    harness.backend.spawn(grandchild, None).await.unwrap();
    let depth2 = harness.requests.recv().await.unwrap();
    assert_eq!(depth2.parent_session_id, "parent", "reparented to root team");
    assert_eq!(depth2.runtime_overrides.spawn_depth, Some(2));
    assert_eq!(
        depth2.runtime_overrides.native_agent.as_ref().unwrap().task_name,
        "/root/lead/sub"
    );
    harness.started.recv().await.unwrap();

    // Complete only the grandchild and verify completion activity routes to `lead-worker`, not `/root`.
    let _ = harness.finish_one.send("sub-worker".into());
    harness
        .backend
        .query("sub-worker", true, Some(1_000))
        .await
        .unwrap();

    let root = mailbox_identity("parent", "parent");
    let root_poll = harness
        .backend
        .native_agent(root, NativeAgentOperation::Wait { timeout_ms: 0 })
        .await
        .unwrap();
    assert_eq!(root_poll["updates"].as_array().unwrap().len(), 0);
    assert_eq!(root_poll["timed_out"], true);

    let lead = mailbox_identity("parent", "lead-worker");
    let lead_poll = harness
        .backend
        .native_agent(lead.clone(), NativeAgentOperation::Wait { timeout_ms: 0 })
        .await
        .unwrap();
    assert_eq!(lead_poll["timed_out"], false);
    assert_eq!(lead_poll["updates"], serde_json::json!(["/root/lead/sub"]));

    // Depth-1 `followup_task` resuming the depth-2 grandchild must preserve `spawn_depth == Some(2)`
    // AND route the resumed completion back to `lead-worker`, never `/root`.
    let followup_msg = native_message(&lead, "/root/lead/sub", "follow up", true);
    let followup_out = harness
        .backend
        .native_agent(
            lead.clone(),
            NativeAgentOperation::Message {
                target: "/root/lead/sub".into(),
                message: followup_msg,
            },
        )
        .await
        .unwrap();
    assert_eq!(followup_out["status"], "queued");
    let resumed_depth2 = harness.requests.recv().await.unwrap();
    assert_eq!(resumed_depth2.parent_session_id, "parent");
    assert_eq!(
        resumed_depth2.runtime_overrides.spawn_depth,
        Some(2),
        "resumed depth-2 grandchild must preserve depth 2"
    );
    harness.started.recv().await.unwrap();
    let resumed_id = resumed_depth2.id.clone();
    let _ = harness.finish_one.send(resumed_id.clone());
    harness
        .backend
        .query(&resumed_id, true, Some(1_000))
        .await
        .unwrap();

    let root_after = harness
        .backend
        .native_agent(
            mailbox_identity("parent", "parent"),
            NativeAgentOperation::Wait { timeout_ms: 0 },
        )
        .await
        .unwrap();
    assert_eq!(
        root_after["timed_out"], true,
        "resumed depth-2 completion must not wake /root"
    );
    let lead_after = harness
        .backend
        .native_agent(lead, NativeAgentOperation::Wait { timeout_ms: 0 })
        .await
        .unwrap();
    assert_eq!(lead_after["timed_out"], false);
    assert_eq!(lead_after["updates"], serde_json::json!(["/root/lead/sub"]));
    harness.actor.abort();
}

#[tokio::test]
async fn reparented_nested_spawn_intersects_spawner_permission_and_capability_ceilings() {
    use xai_grok_permission_rules::types::PermissionCapabilities;
    use xai_tool_types::SubagentCapabilityMode;

    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let mut lead = named_request("lead-worker", "lead");
    lead.runtime_overrides.capability_mode = Some(SubagentCapabilityMode::ReadWrite);
    lead.runtime_overrides.permission_ceiling = Some(PermissionCapabilities::dont_ask());
    harness.backend.spawn(lead, None).await.unwrap();
    let _ = harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();

    // Depth-1 child tries to spawn a grandchild requesting Execute + BypassPermissions.
    let mut grandchild = named_request("sub-worker", "sub");
    grandchild.parent_session_id = "lead-worker".into();
    grandchild.runtime_overrides.capability_mode = Some(SubagentCapabilityMode::Execute);
    grandchild.runtime_overrides.permission_ceiling = Some(PermissionCapabilities::bypass());
    harness.backend.spawn(grandchild, None).await.unwrap();
    let depth2 = harness.requests.recv().await.unwrap();
    assert_eq!(
        depth2.runtime_overrides.capability_mode,
        Some(SubagentCapabilityMode::ReadOnly),
        "ReadWrite ∩ Execute must clamp grandchild capability_mode to ReadOnly"
    );
    assert_eq!(
        depth2.runtime_overrides.permission_ceiling,
        Some(PermissionCapabilities::dont_ask()),
        "DontAsk ∩ Bypass must keep grandchild clamped at DontAsk"
    );
    harness.actor.abort();
}

#[tokio::test]
async fn non_native_v1_child_is_rejected_by_native_agent_operations() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let backend = harness.backend.clone();
    let spawn = tokio::spawn(async move { backend.spawn(request("v1-child", true), None).await });
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();

    let v1_identity = mailbox_identity("parent", "v1-child");
    let err = harness
        .backend
        .native_agent(v1_identity, NativeAgentOperation::List { path_prefix: None })
        .await
        .expect_err("v1 non-native subagent must be rejected by coordinator native_agent gate");
    assert!(err.contains("not active"), "got: {err}");
    spawn.abort();
    harness.actor.abort();
}

#[tokio::test]
async fn depth2_spawn_agent_returns_canonical_hierarchical_task_name() {
    use crate::implementations::grok_build::native_agents::{SpawnAgentInput, SpawnAgentTool};
    use crate::implementations::grok_build::task::backend::SubagentBackendResource;
    use crate::implementations::grok_build::task::types::{
        CurrentPromptIdResource, MaxSubagentDepth, NativeAgentsEnabled, SessionIdResource,
        SubagentDepthCounter,
    };
    use crate::types::output::ToolOutput;
    use crate::types::resources::Resources;
    use crate::types::tool_metadata::test_ctx;
    use std::sync::Arc;

    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let make_resources = |session_id: &str, depth: u32| {
        let mut resources = Resources::new();
        resources.insert(SubagentBackendResource(Arc::new(harness.backend.clone())));
        resources.insert(NativeAgentsEnabled(true));
        resources.insert(AgentMailboxIdentity {
            team_scope_id: "parent".to_owned(),
            agent_id: session_id.to_owned(),
        });
        resources.insert(SessionIdResource(session_id.to_owned()));
        resources.insert(CurrentPromptIdResource("prompt-1".to_owned()));
        resources.insert(SubagentDepthCounter(depth));
        resources.insert(MaxSubagentDepth(2));
        resources
    };

    // Depth-1 spawn from root should resolve to `/root/lead`.
    let lead_out = xai_tool_runtime::Tool::run(
        &SpawnAgentTool,
        test_ctx(make_resources("parent", 0).into_shared()),
        SpawnAgentInput {
            task_name: "lead".to_owned(),
            message: "lead work".to_owned(),
            agent_type: None,
            model: None,
            fork_turns: Some("none".to_owned()),
        },
    )
    .await
    .expect("depth-1 spawn_agent must succeed");
    let ToolOutput::Dynamic(lead_val) = lead_out else {
        panic!("expected dynamic JSON output from spawn_agent");
    };
    assert_eq!(lead_val.value["task_name"], "/root/lead");
    let lead_id = lead_val.value["agent_id"]
        .as_str()
        .expect("agent_id string")
        .to_owned();
    let depth1_req = harness.requests.recv().await.unwrap();
    assert_eq!(depth1_req.id, lead_id);
    harness.started.recv().await.unwrap();

    // Depth-2 spawn from `lead` must return `/root/lead/sub_worker`, never `/root/sub_worker`.
    let sub_out = xai_tool_runtime::Tool::run(
        &SpawnAgentTool,
        test_ctx(make_resources(&lead_id, 1).into_shared()),
        SpawnAgentInput {
            task_name: "sub_worker".to_owned(),
            message: "grandchild work".to_owned(),
            agent_type: None,
            model: None,
            fork_turns: Some("none".to_owned()),
        },
    )
    .await
    .expect("depth-2 spawn_agent must succeed");
    let ToolOutput::Dynamic(sub_val) = sub_out else {
        panic!("expected dynamic JSON output from depth-2 spawn_agent");
    };
    assert_eq!(
        sub_val.value["task_name"], "/root/lead/sub_worker",
        "depth-2 spawn_agent must return the coordinator's resolved canonical task path"
    );
    let depth2_req = harness.requests.recv().await.unwrap();
    assert_eq!(
        depth2_req
            .runtime_overrides
            .native_agent
            .as_ref()
            .unwrap()
            .task_name,
        "/root/lead/sub_worker"
    );
    harness.started.recv().await.unwrap();
    harness.actor.abort();
}

#[tokio::test]
async fn interrupt_agent_cancels_pending_spawn() {
    let mut harness = harness(true, std::time::Duration::from_secs(60));
    let backend = harness.backend.clone();
    let spawn_handle =
        tokio::spawn(async move { backend.spawn(named_request("pending-worker", "worker"), None).await });

    // Wait until the runner receives the request; with `wait_before_start = true` it stays in `pending`.
    let req = harness.requests.recv().await.unwrap();
    assert_eq!(req.id, "pending-worker");
    assert!(
        harness.started.try_recv().is_err(),
        "child must still be pending before interrupt_agent"
    );

    let root = mailbox_identity("parent", "parent");
    let reply = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Interrupt {
                target: "/root/worker".to_owned(),
            },
        )
        .await
        .expect("interrupt_agent on pending spawn must succeed");
    assert_eq!(reply["previous_status"], "pending");

    // Without ever sending `harness.start`, the pending spawn must cancel cleanly.
    let spawn_result = tokio::time::timeout(std::time::Duration::from_secs(5), spawn_handle)
        .await
        .expect("pending spawn must resolve once interrupted")
        .expect("spawn task join")
        .expect("backend spawn result");
    assert!(
        spawn_result.cancelled && !spawn_result.success,
        "interrupted pending spawn must finish cancelled, got {spawn_result:?}"
    );
    assert!(
        harness.started.try_recv().is_err(),
        "interrupted pending spawn must never promote to active"
    );
    harness.actor.abort();
}

#[tokio::test]
async fn cancel_parent_session_wakes_and_clears_native_waiters_for_session() {
    use crate::implementations::grok_build::task::types::NativeAgentRequest;

    let mut harness = harness(false, std::time::Duration::from_secs(60));
    // Start a native child under "parent" so we test both root and child waiters in that session.
    harness
        .backend
        .spawn(named_request("lead-worker", "lead"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();

    let park_waiter = |team: &str, agent: &str| {
        let (tx, rx) = oneshot::channel();
        harness
            .backend
            .sender()
            .send(SubagentEvent::NativeAgent(NativeAgentRequest {
                identity: mailbox_identity(team, agent),
                operation: NativeAgentOperation::Wait { timeout_ms: 60_000 },
                respond_to: tx,
            }))
            .expect("actor channel open");
        rx
    };

    let parent_root_rx = park_waiter("parent", "parent");
    let parent_child_rx = park_waiter("parent", "lead-worker");
    let mut other_rx = park_waiter("other-session", "other-session");

    assert!(matches!(
        parent_backend(&harness).cancel_parent_session().await,
        SubagentCancelOutcome::Cancelled
    ));

    for (label, rx) in [
        ("parent root waiter", parent_root_rx),
        ("parent child waiter", parent_child_rx),
    ] {
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .unwrap_or_else(|_| panic!("{label} must wake immediately on cancel_parent_session"))
            .expect("oneshot must not be dropped")
            .unwrap_or_else(|err| {
                panic!("{label} must receive clean interrupted response, got {err}")
            });
        assert_eq!(out["interrupted"], true, "{label}: {out}");
        assert_eq!(out["timed_out"], false, "{label}: {out}");
        assert_eq!(out["updates"], serde_json::json!([]), "{label}: {out}");
    }

    // Round-trip a List command on the same FIFO channel so any side effects of cancel_parent_session
    // have fully settled before checking the unrelated session's waiter.
    let other_root = mailbox_identity("other-session", "other-session");
    harness
        .backend
        .native_agent(
            other_root.clone(),
            NativeAgentOperation::List { path_prefix: None },
        )
        .await
        .unwrap();
    assert!(
        matches!(other_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
        "cancel_parent_session must spare other sessions' native_waiters"
    );
    harness.actor.abort();
}

#[tokio::test]
async fn teardown_session_wakes_and_clears_native_waiters_without_dropping_channel() {
    use crate::implementations::grok_build::task::types::NativeAgentRequest;

    let harness = harness(false, std::time::Duration::from_secs(60));
    let park_waiter = |team: &str, agent: &str| {
        let (tx, rx) = oneshot::channel();
        harness
            .backend
            .sender()
            .send(SubagentEvent::NativeAgent(NativeAgentRequest {
                identity: mailbox_identity(team, agent),
                operation: NativeAgentOperation::Wait { timeout_ms: 60_000 },
                respond_to: tx,
            }))
            .expect("actor channel open");
        rx
    };

    let parent_rx = park_waiter("parent", "parent");
    let mut other_rx = park_waiter("other-session", "other-session");

    let (done_tx, done_rx) = oneshot::channel();
    harness
        .backend
        .sender()
        .send(SubagentEvent::TeardownSession {
            parent_session_id: "parent".to_owned(),
            respond_to: Some(done_tx),
        })
        .expect("actor channel open");
    done_rx.await.expect("teardown drain ack");

    let out = tokio::time::timeout(std::time::Duration::from_secs(5), parent_rx)
        .await
        .expect("parent waiter must wake immediately on TeardownSession")
        .expect("TeardownSession must notify native_waiters instead of dropping oneshot channel")
        .expect("TeardownSession waiter response must be Ok");
    assert_eq!(out["interrupted"], true, "got {out}");
    assert_eq!(out["timed_out"], false, "got {out}");
    assert_eq!(out["updates"], serde_json::json!([]), "got {out}");

    let other_root = mailbox_identity("other-session", "other-session");
    harness
        .backend
        .native_agent(
            other_root.clone(),
            NativeAgentOperation::List { path_prefix: None },
        )
        .await
        .unwrap();
    assert!(
        matches!(other_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
        "TeardownSession must spare other sessions' native_waiters"
    );
    harness.actor.abort();
}
