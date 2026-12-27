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

fn native_context(
    backend: &ChannelBackend,
    session_id: &str,
    depth: u32,
) -> xai_tool_runtime::ToolCallContext {
    use crate::implementations::grok_build::task::backend::SubagentBackendResource;
    use crate::implementations::grok_build::task::types::{
        CurrentPromptIdResource, MaxSubagentDepth, NativeAgentsEnabled, SessionIdResource,
        SubagentDepthCounter,
    };
    use crate::types::resources::Resources;
    use crate::types::tool_metadata::test_ctx;

    let mut resources = Resources::new();
    resources.insert(SubagentBackendResource(Arc::new(backend.clone())));
    resources.insert(NativeAgentsEnabled(true));
    resources.insert(mailbox_identity("parent", session_id));
    resources.insert(SessionIdResource(session_id.to_owned()));
    resources.insert(CurrentPromptIdResource("prompt-1".to_owned()));
    resources.insert(SubagentDepthCounter(depth));
    resources.insert(MaxSubagentDepth(2));
    test_ctx(resources.into_shared())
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

fn park_waiter(
    harness: &Harness,
    team: &str,
    agent: &str,
) -> oneshot::Receiver<Result<serde_json::Value, String>> {
    use crate::implementations::grok_build::task::types::NativeAgentRequest;

    let (respond_to, rx) = oneshot::channel();
    harness
        .backend
        .sender()
        .send(SubagentEvent::NativeAgent(NativeAgentRequest {
            identity: mailbox_identity(team, agent),
            operation: NativeAgentOperation::Wait { timeout_ms: 60_000 },
            respond_to,
        }))
        .expect("actor channel open");
    rx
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
    use xai_grok_permission_rules::types::PermissionCapabilities;

    let mut harness = harness_with_options(
        RunnerBehavior {
            durable_resume_metadata: Some(|_| DurableResumeMetadata {
                subagent_type: "explore".into(),
                spawn_depth: None,
                ceiling: SubagentInheritedCeiling {
                    capability_mode: None,
                    permission_ceiling: Some(PermissionCapabilities::dont_ask()),
                },
            }),
            ..Default::default()
        },
        CoordinatorConfig::default(),
    );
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
            queued_followup_ceiling: None,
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
        resumed.runtime_overrides.permission_ceiling,
        Some(PermissionCapabilities::dont_ask())
    );
    assert_eq!(resumed.runtime_overrides.spawn_depth, Some(1));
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
async fn native_followup_intersects_resolved_caller_and_idle_target_permissions() {
    use xai_grok_permission_rules::types::PermissionCapabilities;

    let mut harness = harness_with_options(
        RunnerBehavior {
            resolve_ceiling: Some(|request| {
                let definition = match request.subagent_type.as_str() {
                    "explicit-default" => PermissionCapabilities::default_ask(),
                    _ => PermissionCapabilities::unrestricted(),
                };
                SubagentInheritedCeiling {
                    capability_mode: None,
                    permission_ceiling: Some(
                        PermissionCapabilities::bypass().intersect(definition),
                    ),
                }
            }),
            ..Default::default()
        },
        CoordinatorConfig::default(),
    );
    for (id, definition) in [("target", "unrestricted"), ("caller", "explicit-default")] {
        let mut agent = named_request(id, id);
        agent.subagent_type = definition.into();
        harness.backend.spawn(agent, None).await.unwrap();
        let request = harness.requests.recv().await.unwrap();
        assert_eq!(request.runtime_overrides.permission_ceiling, None);
        harness.started.recv().await.unwrap();
    }
    harness.finish_one.send("target".into()).unwrap();
    harness.completions.recv().await.unwrap();

    // The second restart is by the bypass root. The target must retain the
    // restriction acquired on the first restart.
    for caller in ["caller", "parent"] {
        let identity = mailbox_identity("parent", caller);
        let message = native_message(&identity, "/root/target", "continue", true);
        harness
            .backend
            .native_agent(
                identity,
                NativeAgentOperation::Message {
                    target: "/root/target".into(),
                    message,
                },
            )
            .await
            .unwrap();
        let resumed = harness.requests.recv().await.unwrap();
        assert_eq!(
            resumed.runtime_overrides.permission_ceiling,
            Some(PermissionCapabilities::default_ask())
        );
        assert_eq!(resumed.runtime_overrides.spawn_depth, Some(1));
        harness.started.recv().await.unwrap();
        harness.finish_one.send(resumed.id).unwrap();
        harness.completions.recv().await.unwrap();
    }

    // A closing turn refuses live delivery. Both queued follow-ups execute
    // together even though the last one was sent by the root.
    harness.followups.close();
    let mut queued = named_request("queued", "queued");
    queued.subagent_type = "unrestricted".into();
    harness.backend.spawn(queued, None).await.unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();
    for caller in ["caller", "parent"] {
        let identity = mailbox_identity("parent", caller);
        let message = native_message(&identity, "/root/queued", "continue", true);
        let ack = harness
            .backend
            .native_agent(
                identity,
                NativeAgentOperation::Message {
                    target: "/root/queued".into(),
                    message,
                },
            )
            .await
            .unwrap();
        assert_eq!(ack["status"], "queued");
    }
    harness.finish_one.send("caller".into()).unwrap();
    harness.completions.recv().await.unwrap();
    harness.finish_one.send("queued".into()).unwrap();
    let resumed = tokio::time::timeout(std::time::Duration::from_secs(2), harness.requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.resume_from.as_deref(), Some("queued"));
    assert_eq!(
        resumed.runtime_overrides.permission_ceiling,
        Some(PermissionCapabilities::default_ask())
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
    use crate::types::output::ToolOutput;

    let mut harness = harness(false, std::time::Duration::from_secs(60));

    // Depth-1 spawn from root should resolve to `/root/lead`.
    let lead_out = xai_tool_runtime::Tool::run(
        &SpawnAgentTool,
        native_context(&harness.backend, "parent", 0),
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
        native_context(&harness.backend, &lead_id, 1),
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
async fn nested_native_starts_reject_before_reserving_names_at_capacity() {
    use crate::implementations::grok_build::native_agents::{
        FollowupTaskInput, FollowupTaskTool, SpawnAgentInput, SpawnAgentTool,
    };
    use xai_tool_runtime::Tool;

    let (config, mut notices) = limited_with_sink(1, LimitBehavior::Queue);
    let mut harness = harness_with_config(false, config);
    harness
        .backend
        .spawn(named_request("idle-id", "idle"), None)
        .await
        .unwrap();
    harness.started.recv().await.unwrap();
    harness.finish_one.send("idle-id".into()).unwrap();
    harness.completions.recv().await.unwrap();
    harness
        .backend
        .spawn(named_request("lead", "lead"), None)
        .await
        .unwrap();
    harness.started.recv().await.unwrap();
    let before = harness.backend.registry_counts().await;

    let spawn = SpawnAgentTool.run(
        native_context(&harness.backend, "lead", 1),
        SpawnAgentInput {
            task_name: "nested".into(),
            message: "new task".into(),
            agent_type: None,
            model: None,
            fork_turns: Some("none".into()),
        },
    );
    let followup = FollowupTaskTool.run(
        native_context(&harness.backend, "lead", 1),
        FollowupTaskInput {
            target: "/root/idle".into(),
            message: "continue".into(),
        },
    );
    let (spawn, followup) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(spawn, followup)
    })
    .await
    .expect("neither tool may wait for the caller's slot");
    for result in [spawn, followup] {
        assert!(result.is_err());
        let notice = notices.try_recv().unwrap();
        assert_eq!(
            notice.decision,
            SubagentLimitDecision::RejectedAtConcurrentLimit { limit: 1 }
        );
        assert_eq!(notice.queue_depth, 0);
    }
    assert_eq!(harness.backend.registry_counts().await, before);
    let roster = harness
        .backend
        .native_agent(
            mailbox_identity("parent", "parent"),
            NativeAgentOperation::List { path_prefix: None },
        )
        .await
        .unwrap();
    let agents = roster["agents"].as_array().unwrap();
    assert!(
        !agents
            .iter()
            .any(|agent| agent["task_name"] == "/root/lead/nested")
    );
    assert!(
        agents
            .iter()
            .any(|agent| agent["task_name"] == "/root/idle" && agent["agent_id"] == "idle-id")
    );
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
async fn cancelled_and_rejected_registered_spawns_notify_only_their_spawner() {
    for behavior in [LimitBehavior::Queue, LimitBehavior::Fail] {
        let mut harness = harness_with_config(false, limited(1, behavior));
        harness
            .backend
            .spawn(named_request("lead", "lead"), None)
            .await
            .unwrap();
        harness.started.recv().await.unwrap();
        let mut root = park_waiter(&harness, "parent", "parent");
        let mut lead = park_waiter(&harness, "parent", "lead");

        let backend = session_backend(&harness, "lead");
        let (registered, result) =
            spawn_noting_registration(backend.clone(), named_request("nested", "nested"));
        if behavior == LimitBehavior::Queue {
            registered.await.unwrap();
            assert!(matches!(
                backend.cancel("nested").await,
                SubagentCancelOutcome::Cancelled
            ));
        } else {
            assert!(registered.await.is_err());
        }
        let result = result.await.unwrap().unwrap();
        assert!(!result.success);
        assert_eq!(result.cancelled, behavior == LimitBehavior::Queue);
        harness.completions.recv().await.unwrap();
        assert_eq!(
            lead.try_recv().unwrap().unwrap()["updates"],
            serde_json::json!(["/root/lead/nested"])
        );
        assert!(matches!(
            root.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        harness.actor.abort();
    }
}

#[tokio::test]
async fn cancel_parent_session_wakes_and_clears_native_waiters_for_session() {
    let mut harness = harness_with_config(false, limited(1, LimitBehavior::Queue));
    // Start a native child under "parent" so we test both root and child waiters in that session.
    harness
        .backend
        .spawn(named_request("lead-worker", "lead"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();

    let (registered, queued) =
        spawn_noting_registration(parent_backend(&harness), named_request("queued", "queued"));
    registered.await.unwrap();
    let parent_root_rx = park_waiter(&harness, "parent", "parent");
    let parent_child_rx = park_waiter(&harness, "parent", "lead-worker");
    let mut other_rx = park_waiter(&harness, "other-session", "other-session");

    assert!(matches!(
        parent_backend(&harness).cancel_parent_session().await,
        SubagentCancelOutcome::Cancelled
    ));
    assert!(queued.await.unwrap().unwrap().cancelled);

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
    let mut harness = harness_with_options(
        RunnerBehavior {
            wait_after_cancel: true,
            ..Default::default()
        },
        limited(1, LimitBehavior::Queue),
    );
    harness
        .backend
        .spawn(named_request("active", "active"), None)
        .await
        .unwrap();
    harness.started.recv().await.unwrap();
    let (registered, queued) =
        spawn_noting_registration(parent_backend(&harness), named_request("queued", "queued"));
    registered.await.unwrap();
    let parent_rx = park_waiter(&harness, "parent", "parent");
    let mut other_rx = park_waiter(&harness, "other-session", "other-session");

    let (done_tx, done_rx) = oneshot::channel();
    harness
        .backend
        .sender()
        .send(SubagentEvent::TeardownSession {
            parent_session_id: "parent".to_owned(),
            respond_to: Some(done_tx),
        })
        .expect("actor channel open");
    assert!(queued.await.unwrap().unwrap().cancelled);

    let out = tokio::time::timeout(std::time::Duration::from_secs(5), parent_rx)
        .await
        .expect("parent waiter must wake immediately on TeardownSession")
        .expect("TeardownSession must notify native_waiters instead of dropping oneshot channel")
        .expect("TeardownSession waiter response must be Ok");
    assert_eq!(out["interrupted"], true, "got {out}");
    assert_eq!(out["timed_out"], false, "got {out}");
    assert_eq!(out["updates"], serde_json::json!([]), "got {out}");

    // Reload the same team before the old runner exits. Neither the queued
    // cancellation nor the late completion may create activity for it.
    let root = mailbox_identity("parent", "parent");
    let poll = || {
        harness
            .backend
            .native_agent(root.clone(), NativeAgentOperation::Wait { timeout_ms: 0 })
    };
    assert_eq!(poll().await.unwrap()["timed_out"], true);
    harness.finish.send(()).unwrap();
    done_rx.await.expect("teardown drain ack");
    assert_eq!(poll().await.unwrap()["timed_out"], true);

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

#[test]
fn native_wait_timeout_clamp_enforces_10s_floor_3600s_ceiling_and_zero_poll() {
    use crate::implementations::grok_build::task::types::{
        MAX_WAIT_TIMEOUT_MS, MIN_WAIT_TIMEOUT_MS, clamp_native_wait_timeout_ms,
        clamp_native_wait_timeout_ms_with_bounds,
    };
    assert_eq!(clamp_native_wait_timeout_ms(0), 0);
    assert_eq!(clamp_native_wait_timeout_ms(1), MIN_WAIT_TIMEOUT_MS);
    assert_eq!(clamp_native_wait_timeout_ms(9_999), MIN_WAIT_TIMEOUT_MS);
    assert_eq!(clamp_native_wait_timeout_ms(10_000), 10_000);
    assert_eq!(clamp_native_wait_timeout_ms(60_000), 60_000);
    assert_eq!(clamp_native_wait_timeout_ms(3_600_001), MAX_WAIT_TIMEOUT_MS);

    // Custom [agent_teams] bounds stay inside [10_000, 3_600_000] and preserve 0 poll.
    assert_eq!(
        clamp_native_wait_timeout_ms_with_bounds(0, Some(20_000), Some(60_000)),
        0
    );
    assert_eq!(
        clamp_native_wait_timeout_ms_with_bounds(12_000, Some(20_000), Some(60_000)),
        20_000
    );
    assert_eq!(
        clamp_native_wait_timeout_ms_with_bounds(90_000, Some(20_000), Some(60_000)),
        60_000
    );
    assert_eq!(
        clamp_native_wait_timeout_ms_with_bounds(5_000, Some(1_000), Some(9_999_999)),
        MIN_WAIT_TIMEOUT_MS
    );
}

#[tokio::test]
async fn native_mailbox_enforces_depth_64_and_32kib_body_limit_without_silent_truncation() {
    use crate::implementations::grok_build::task::types::{
        MAX_TEAM_MAILBOX_DEPTH, MAX_TEAM_MESSAGE_BYTES,
    };

    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let worker_id = uuid::Uuid::now_v7().to_string();
    harness
        .backend
        .spawn(named_request(&worker_id, "worker"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();
    harness.finish_one.send(worker_id.clone()).unwrap();
    harness.completions.recv().await.unwrap();

    let root = mailbox_identity("parent", "parent");

    // Oversized (>32 KiB) message body must be rejected before enqueueing.
    let oversized = native_message(
        &root,
        "/root/worker",
        &"x".repeat(MAX_TEAM_MESSAGE_BYTES + 1),
        false,
    );
    let err = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message: oversized,
            },
        )
        .await
        .unwrap_err();
    assert!(err.contains("32768"), "unexpected error: {err}");

    // Queue exactly 64 passive messages: all must succeed with status "queued".
    for idx in 0..MAX_TEAM_MAILBOX_DEPTH {
        let mut msg = native_message(&root, "/root/worker", &format!("msg-{idx:02}"), false);
        msg.message_id = format!("m-{idx:02}");
        let out = harness
            .backend
            .native_agent(
                root.clone(),
                NativeAgentOperation::Message {
                    target: "/root/worker".into(),
                    message: msg,
                },
            )
            .await
            .unwrap();
        assert_eq!(out["status"], "queued");
    }

    // 65th message must be rejected loudly at enqueue time (never silently truncated on reload).
    let mut overflow = native_message(&root, "/root/worker", "msg-64-overflow", false);
    overflow.message_id = "m-64".into();
    let full_err = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message: overflow,
            },
        )
        .await
        .unwrap_err();
    assert!(full_err.contains("64"), "unexpected overflow error: {full_err}");

    // Persisted registry must contain all 64 queued messages with zero truncation.
    let saved = harness
        .registry
        .lock()
        .unwrap()
        .get("parent")
        .cloned()
        .expect("saved registry");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].mailbox.len(), MAX_TEAM_MAILBOX_DEPTH);
    harness.actor.abort();

    // Reload into a fresh coordinator and verify all 64 messages survive restart intact.
    let reloaded = harness_with_options(RunnerBehavior::default(), CoordinatorConfig::default());
    reloaded
        .registry
        .lock()
        .unwrap()
        .insert("parent".to_owned(), saved);
    let roster = reloaded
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
            .any(|agent| agent["task_name"] == "/root/worker")
    );
    // Attempting to enqueue a 65th passive message after reload must still hit the 64 cap.
    let post_reload_err = reloaded
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message: native_message(&root, "/root/worker", "post-reload-65th", false),
            },
        )
        .await
        .unwrap_err();
    assert!(
        post_reload_err.contains("64"),
        "expected cap 64 after reload, got: {post_reload_err}"
    );
    reloaded.actor.abort();
}

#[tokio::test]
async fn native_queued_followups_drain_in_strict_fifo_order() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    harness
        .refuse_live_followups
        .store(true, std::sync::atomic::Ordering::Release);
    harness
        .backend
        .spawn(named_request("fifo-worker", "worker"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();

    let root = mailbox_identity("parent", "parent");
    let sequence = [
        ("passive-0", false, None),
        ("followup-1", true, Some("prompt-1")),
        ("passive-2", false, None),
        ("followup-2", true, Some("prompt-2")),
        ("followup-3", true, Some("prompt-3")),
    ];
    for (idx, (body, is_followup, prompt_id)) in sequence.iter().enumerate() {
        let mut msg = native_message(&root, "/root/worker", body, *is_followup);
        msg.message_id = format!("fifo-{idx}");
        if let Some(native) = msg.native.as_mut() {
            native.trigger_prompt_id = prompt_id.map(str::to_owned);
        }
        let ack = harness
            .backend
            .native_agent(
                root.clone(),
                NativeAgentOperation::Message {
                    target: "/root/worker".into(),
                    message: msg,
                },
            )
            .await
            .unwrap();
        assert_eq!(ack["status"], "queued");
    }

    // Re-enable live delivery for the resumed turn, then complete turn 1.
    harness
        .refuse_live_followups
        .store(false, std::sync::atomic::Ordering::Release);
    harness.finish_one.send("fifo-worker".into()).unwrap();
    harness.completions.recv().await.unwrap();

    let resumed = tokio::time::timeout(std::time::Duration::from_secs(2), harness.requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.resume_from.as_deref(), Some("fifo-worker"));
    // FIFO: the FIRST queued follow-up (prompt-1), never the last (prompt-3), triggers the resume.
    assert_eq!(resumed.parent_prompt_id.as_deref(), Some("prompt-1"));
    harness.started.recv().await.unwrap();

    let mut delivered_bodies = Vec::new();
    for _ in 0..sequence.len() {
        let delivered =
            tokio::time::timeout(std::time::Duration::from_secs(2), harness.followups.recv())
                .await
                .unwrap()
                .unwrap();
        delivered_bodies.push(delivered.body);
    }
    assert_eq!(
        delivered_bodies,
        vec![
            "passive-0",
            "followup-1",
            "passive-2",
            "followup-2",
            "followup-3",
        ]
    );
    harness.actor.abort();
}

#[tokio::test]
async fn native_residency_cap_wait_bounds_topology_and_ambient_triage_propagate() {
    use crate::implementations::grok_build::task::types::TeamTopologyMode;

    let mut harness = harness_with_options(
        RunnerBehavior {
            team_topology: Some(TeamTopologyMode::HubAndSpoke),
            team_wait_timeout_bounds: (Some(20_000), Some(60_000)),
            team_max_resident_workers: Some(2),
            ..Default::default()
        },
        CoordinatorConfig::default(),
    );

    // Spawn 2 active workers -> fills residency cap of 2.
    for (id, name) in [("w1", "alpha"), ("w2", "beta")] {
        harness
            .backend
            .spawn(named_request(id, name), None)
            .await
            .unwrap();
        harness.requests.recv().await.unwrap();
        harness.started.recv().await.unwrap();
    }

    // 3rd active worker must be rejected while both resident workers have active turns.
    let w3_res = harness
        .backend
        .spawn(named_request("w3", "gamma"), None)
        .await
        .unwrap();
    assert!(!w3_res.success);
    assert!(
        w3_res
            .error
            .as_deref()
            .is_some_and(|msg| msg.contains("resident worker cap (2)")),
        "expected residency cap rejection, got: {:?}",
        w3_res.error
    );

    // Finish w1 so it becomes idle and evictable -> spawning w3 now succeeds via LRU eviction.
    harness.finish_one.send("w1".into()).unwrap();
    harness.completions.recv().await.unwrap();
    let w3_ok = harness
        .backend
        .spawn(named_request("w3", "gamma"), None)
        .await
        .unwrap();
    assert!(w3_ok.success);
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();

    // HubAndSpoke blocks direct peer-to-peer mail (w2 -> w3).
    let w2 = mailbox_identity("parent", "w2");
    let peer_err = harness
        .backend
        .native_agent(
            w2.clone(),
            NativeAgentOperation::Message {
                target: "/root/gamma".into(),
                message: native_message(&w2, "/root/gamma", "peer hello", false),
            },
        )
        .await
        .unwrap_err();
    assert!(peer_err.contains("HubAndSpoke"), "unexpected err: {peer_err}");

    // Ambient triage coalesces duplicate non-urgent notifications while recipient is busy.
    harness
        .refuse_live_followups
        .store(true, std::sync::atomic::Ordering::Release);
    let root = mailbox_identity("parent", "parent");
    let first = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/beta".into(),
                message: native_message(&root, "/root/beta", "status ping", false),
            },
        )
        .await
        .unwrap();
    assert_eq!(first["status"], "queued");
    let dup = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/beta".into(),
                message: native_message(&root, "/root/beta", "status ping", false),
            },
        )
        .await
        .unwrap();
    assert_eq!(dup["status"], "superseded");
    assert_eq!(dup["reason"], "coalesced_duplicate_non_urgent_burst");

    harness.actor.abort();
}

#[tokio::test]
async fn notify_native_completion_preserves_queued_followup_when_resume_is_blocked() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    harness
        .refuse_live_followups
        .store(true, std::sync::atomic::Ordering::Release);
    let worker_id = uuid::Uuid::now_v7().to_string();
    harness
        .backend
        .spawn(named_request(&worker_id, "worker"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();

    // Queue passive-0, followup-1, passive-2 while the worker is busy.
    let root = mailbox_identity("parent", "parent");
    for (idx, (body, triggers)) in [
        ("passive-0", false),
        ("followup-1", true),
        ("passive-2", false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut msg = native_message(&root, "/root/worker", body, triggers);
        msg.message_id = format!("keep-{idx}");
        let ack = harness
            .backend
            .native_agent(
                root.clone(),
                NativeAgentOperation::Message {
                    target: "/root/worker".into(),
                    message: msg,
                },
            )
            .await
            .unwrap();
        assert_eq!(ack["status"], "queued");
    }

    // Stop the parent session right before the worker completes so resume inside
    // `notify_native_completion` fails with "The parent session is stopped".
    parent_backend(&harness).cancel_parent_session().await;
    let _ = harness.finish_one.send(worker_id.clone());
    harness.completions.recv().await.unwrap();

    // No resumed worker was started, AND followup-1 must NOT be silently dropped:
    // it must remain in its exact FIFO index (index 1) in the persisted mailbox!
    assert!(harness.requests.try_recv().is_err());
    let saved = harness
        .registry
        .lock()
        .unwrap()
        .get("parent")
        .cloned()
        .expect("saved registry");
    assert_eq!(saved.len(), 1);
    let bodies: Vec<&str> = saved[0].mailbox.iter().map(|m| m.body.as_str()).collect();
    assert_eq!(bodies, vec!["passive-0", "followup-1", "passive-2"]);
    harness.actor.abort();
}

#[tokio::test]
async fn native_followup_to_full_idle_mailbox_rejects_without_spawning_resumed_worker() {
    use crate::implementations::grok_build::task::types::MAX_TEAM_MAILBOX_DEPTH;

    let mut harness = harness(false, std::time::Duration::from_secs(60));
    let worker_id = uuid::Uuid::now_v7().to_string();
    harness
        .backend
        .spawn(named_request(&worker_id, "worker"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();
    harness.finish_one.send(worker_id.clone()).unwrap();
    harness.completions.recv().await.unwrap();

    let root = mailbox_identity("parent", "parent");
    for idx in 0..MAX_TEAM_MAILBOX_DEPTH {
        let mut msg = native_message(&root, "/root/worker", &format!("passive-{idx}"), false);
        msg.message_id = format!("full-{idx}");
        let ack = harness
            .backend
            .native_agent(
                root.clone(),
                NativeAgentOperation::Message {
                    target: "/root/worker".into(),
                    message: msg,
                },
            )
            .await
            .unwrap();
        assert_eq!(ack["status"], "queued");
    }

    // Sending a 65th triggering follow-up to the full IdleParked worker must fail
    // BEFORE calling `handle_spawn` (no phantom resumed worker, agent_id unchanged).
    let err = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/worker".into(),
                message: native_message(&root, "/root/worker", "overflow-followup", true),
            },
        )
        .await
        .unwrap_err();
    assert!(err.contains("64"), "expected mailbox-full error, got: {err}");
    assert!(
        harness.requests.try_recv().is_err(),
        "must not spawn a resumed worker when recipient mailbox is already full"
    );
    let saved = harness
        .registry
        .lock()
        .unwrap()
        .get("parent")
        .cloned()
        .expect("saved registry");
    assert_eq!(saved[0].agent_id, worker_id);
    assert_eq!(saved[0].mailbox.len(), MAX_TEAM_MAILBOX_DEPTH);
    harness.actor.abort();
}

#[tokio::test]
async fn native_residency_protects_queued_workers_and_does_not_evict_on_admission_reject() {
    use crate::implementations::grok_build::task::admission::{LimitBehavior, SubagentLimits};

    // Part A (F-32): Queued spawns must NOT eagerly evict idle resident workers while queued;
    // they reserve residency only when dequeued to start.
    let mut queued_harness = harness_with_options(
        RunnerBehavior {
            team_max_resident_workers: Some(2),
            ..Default::default()
        },
        CoordinatorConfig {
            limits: SubagentLimits {
                max_concurrent: 1,
                behavior: LimitBehavior::Queue,
            },
            ..CoordinatorConfig::default()
        },
    );
    // w1 runs and finishes -> w1 is idle & resident.
    queued_harness
        .backend
        .spawn(named_request("w1", "alpha"), None)
        .await
        .unwrap();
    queued_harness.requests.recv().await.unwrap();
    queued_harness.started.recv().await.unwrap();
    queued_harness.finish_one.send("w1".into()).unwrap();
    queued_harness.completions.recv().await.unwrap();

    // w2 starts active -> residency is [w1 (idle), w2 (active)], full at cap 2.
    queued_harness
        .backend
        .spawn(named_request("w2", "beta"), None)
        .await
        .unwrap();
    queued_harness.requests.recv().await.unwrap();
    queued_harness.started.recv().await.unwrap();

    // w3 enters self.queued (max_concurrent=1) and must NOT eagerly evict idle w1.
    let w3_backend = queued_harness.backend.clone();
    let w3_task =
        tokio::spawn(async move { w3_backend.spawn(named_request("w3", "gamma"), None).await });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    assert_eq!(
        queued_harness
            .residencies
            .lock()
            .unwrap()
            .get("parent")
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["w1", "w2"],
        "queued w3 must not eagerly evict idle w1 before dequeue"
    );

    // Once w2 finishes, w3 dequeues to start and admits into residency (evicting idle w1).
    queued_harness.finish_one.send("w2".into()).unwrap();
    queued_harness.completions.recv().await.unwrap();
    let w3_res = w3_task.await.unwrap().unwrap();
    assert!(w3_res.success, "queued w3 should start after w2 completes");
    queued_harness.requests.recv().await.unwrap();
    queued_harness.started.recv().await.unwrap();
    assert_eq!(
        queued_harness
            .residencies
            .lock()
            .unwrap()
            .get("parent")
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["w2", "w3"],
        "dequeued w3 should reserve residency upon start"
    );
    queued_harness.actor.abort();

    // Part B: AdmissionDecision::Reject (LimitBehavior::Fail) must NOT evict an idle resident worker.
    let mut reject_harness = harness_with_options(
        RunnerBehavior {
            team_max_resident_workers: Some(2),
            ..Default::default()
        },
        CoordinatorConfig {
            limits: SubagentLimits {
                max_concurrent: 1,
                behavior: LimitBehavior::Fail,
            },
            ..CoordinatorConfig::default()
        },
    );
    // Spawn w1 and finish it -> w1 is idle & resident.
    reject_harness
        .backend
        .spawn(named_request("w1", "alpha"), None)
        .await
        .unwrap();
    reject_harness.requests.recv().await.unwrap();
    reject_harness.started.recv().await.unwrap();
    reject_harness.finish_one.send("w1".into()).unwrap();
    reject_harness.completions.recv().await.unwrap();

    // Spawn w2 -> active & resident (residency is now [w1 (idle), w2 (active)], full at cap 2).
    reject_harness
        .backend
        .spawn(named_request("w2", "beta"), None)
        .await
        .unwrap();
    reject_harness.requests.recv().await.unwrap();
    reject_harness.started.recv().await.unwrap();

    // Spawn w3 -> hits AdmissionDecision::Reject (max_concurrent=1, LimitBehavior::Fail).
    // w1 must NOT be evicted from residency by the rejected spawn!
    let w3_reject = reject_harness
        .backend
        .spawn(named_request("w3", "gamma"), None)
        .await
        .unwrap();
    assert!(!w3_reject.success);
    assert_eq!(
        reject_harness
            .residencies
            .lock()
            .unwrap()
            .get("parent")
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["w1", "w2"],
        "AdmissionDecision::Reject must not evict idle resident worker w1"
    );
    reject_harness.actor.abort();
}

#[tokio::test]
async fn f17_teardown_session_rejects_unread_mailbox_and_persists_empty_registry() {
    let mut harness = harness(false, std::time::Duration::from_secs(60));
    harness
        .backend
        .spawn(named_request("w1", "alpha"), None)
        .await
        .unwrap();
    harness.requests.recv().await.unwrap();
    harness.started.recv().await.unwrap();

    // Queue an unread message into w1's mailbox while w1 is busy.
    let root = mailbox_identity("parent", "parent");
    let mut msg = native_message(&root, "/root/alpha", "queued before teardown", false);
    msg.message_id = "msg-unread-teardown".to_owned();
    let sent = harness
        .backend
        .native_agent(
            root,
            NativeAgentOperation::Message {
                target: "/root/alpha".to_owned(),
                message: msg,
            },
        )
        .await
        .unwrap();
    assert_eq!(sent["status"], "queued");

    let (tx, rx) = oneshot::channel();
    harness
        .backend
        .sender()
        .send(SubagentEvent::TeardownSession {
            parent_session_id: "parent".to_owned(),
            respond_to: Some(tx),
        })
        .unwrap();
    harness.finish_one.send("w1".into()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), rx)
        .await
        .expect("teardown drain ack")
        .unwrap();

    // Registry must have been persisted empty (no stale persisted worker/mail left behind).
    let saved = harness
        .registry
        .lock()
        .unwrap()
        .get("parent")
        .cloned()
        .unwrap_or_default();
    assert!(
        saved.is_empty(),
        "TeardownSession must persist an empty native agent registry, got: {saved:?}"
    );
    harness.actor.abort();
}

#[tokio::test]
async fn r37_legacy_mailbox_depth_over_64_is_grandfathered_on_load() {
    let root = mailbox_identity("parent", "parent");
    let source_id = uuid::Uuid::now_v7().to_string();
    let oversized_mailbox: Vec<AgentMailboxMessage> = (0..70)
        .map(|idx| {
            let mut msg = native_message(&root, &source_id, &format!("legacy message {idx}"), false);
            msg.message_id = format!("legacy-{idx}");
            msg
        })
        .collect();
    let harness = harness(false, std::time::Duration::from_secs(60));
    harness.registry.lock().unwrap().insert(
        "parent".into(),
        vec![NativeAgentRecord {
            task_name: "/root/legacy".into(),
            agent_id: source_id.clone(),
            agent_type: "general-purpose".into(),
            model: None,
            cwd: None,
            mailbox: oversized_mailbox,
            queued_followup_ceiling: None,
        }],
    );
    // Listing triggers hydration from the persisted store; spawning a sibling persists the
    // hydrated state back so we can assert all 70 grandfathered entries survived intact, while
    // a new 71st send is still rejected at cap 64.
    let listed = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::List { path_prefix: None },
        )
        .await
        .unwrap();
    assert!(
        listed["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["task_name"] == "/root/legacy")
    );
    let err = harness
        .backend
        .native_agent(
            root.clone(),
            NativeAgentOperation::Message {
                target: "/root/legacy".into(),
                message: native_message(&root, "/root/legacy", "overflow-71", false),
            },
        )
        .await
        .unwrap_err();
    assert!(err.contains("64"), "expected mailbox-full error above 64, got: {err}");
    let saved = harness
        .registry
        .lock()
        .unwrap()
        .get("parent")
        .cloned()
        .expect("saved registry");
    let legacy = saved
        .iter()
        .find(|rec| rec.task_name == "/root/legacy")
        .expect("legacy record retained");
    assert_eq!(
        legacy.mailbox.len(),
        70,
        "all >64 legacy mailbox messages must be grandfathered"
    );
    harness.actor.abort();
}
