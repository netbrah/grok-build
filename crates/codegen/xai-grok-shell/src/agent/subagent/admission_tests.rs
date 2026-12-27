use super::*;
use crate::session::persistence::{TestGrokHomeGuard, store_actor::tests::test_store};

fn contract(runtime: &str, tier: u8) -> SubagentContract {
    SubagentContract {
        schema_version: 1,
        child: format!("child-{runtime}"),
        parent: "parent".into(),
        root: "parent".into(),
        spawner: "parent".into(),
        attempt: "one".into(),
        subagent_type: "explore".into(),
        tier,
        task_digest: digest(b"inspect"),
        ceiling: SubagentInheritedCeiling {
            capability_mode: None,
            permission_ceiling: Some(PermissionMode::Default.capabilities()),
        },
        allowed_tools: vec!["GrokBuild:read_file".into(), "GrokBuild:list_dir".into()],
        runtime: runtime.into(),
        depth: 1,
        model: "model".into(),
        binding_ref: binding("model", runtime),
        workspace: "/tmp".into(),
        isolation: false,
        fork: None,
        resume_from: None,
        resumable: tier == 2,
        group: None,
        time_limit_ms: Some(1_000),
        spawning_turn: Some("turn".into()),
        team_id: None,
        team_role: None,
        topology_mode: None,
    }
}

fn source(worker: &SubagentContract) -> ResumeSourceData {
    ResumeSourceData {
        child_session_id: worker.child.clone(),
        subagent_id: worker.child.clone(),
        child_cwd: worker.workspace.clone(),
        worktree_path: None,
        snapshot_ref: None,
        subagent_type: worker.subagent_type.clone(),
        persona: None,
        model_id: Some(worker.model.clone()),
    }
}

fn result(worker: &SubagentContract, output: &str) -> SubagentResult {
    SubagentResult {
        child_session_id: worker.child.clone(),
        subagent_id: worker.child.clone(),
        output: output.into(),
        success: true,
        ..Default::default()
    }
}

#[test]
fn stateless_requires_builtin_provenance_fresh_context_and_final_tools() {
    for (role, mut definition) in [
        ("explore", AgentDefinition::explore()),
        ("plan", AgentDefinition::plan()),
    ] {
        let mut request = super::super::tests::auto_wake_test_request("worker");
        request.subagent_type = role.into();
        assert!(stateless(&request, &definition, false, false), "{role}");
        assert!(!stateless(&request, &definition, true, false));
        assert!(!stateless(&request, &definition, false, true));
        request.context = xai_tool_types::SubagentContextRequest::FORK;
        assert!(!stateless(&request, &definition, false, false));
        request.context = xai_tool_types::SubagentContextRequest::FRESH;
        definition.tool_config.tools[0].id = "GrokBuild:write_file".into();
        assert!(!stateless(&request, &definition, false, false));
        let mut shadow = AgentDefinition::builtin_defaults(role, "");
        shadow.tool_config = AgentDefinition::explore().tool_config;
        shadow.permission_mode = PermissionMode::Plan;
        assert!(!stateless(&request, &shadow, false, false));
    }
}

#[tokio::test]
async fn stateless_admission_stores_result_and_spill_only_in_parent() {
    let (home, handle, _chat, dir) = test_store().await;
    let _guard = TestGrokHomeGuard::set(home.path());
    let store = ParentStore { tx: handle.tx, dir };
    let worker = contract("native", 1);
    let accepted = store.admit(worker.clone(), false).await.unwrap();
    assert!(accepted.admission.contract_cut.is_none());
    let exact = "é".repeat(LIMIT / 2);
    let (preview, reference) = store.render(&exact).await.unwrap();
    assert_eq!(preview, exact);
    assert!(reference.is_none());
    let long = format!("{exact}a");
    let mut result = result(&worker, &long);
    let receipt = store
        .seal(&accepted, &mut result, Ending::Completed, None)
        .await
        .unwrap();
    assert!(receipt.child_cut.is_none());
    assert!(result.output.len() <= LIMIT);
    let reference = receipt.terminal.output_ref.as_ref().unwrap();
    assert_eq!(
        store_actor::read_spill(&store.tx, reference).await.unwrap(),
        long.as_bytes()
    );
    let id = serde_json::to_string(&(&store.dir, worker.key("terminal"))).unwrap();
    assert_eq!(load_output(&id).unwrap(), result.output);
    assert!(store.revive(&source(&worker), "parent").await.is_err());
    assert!(!worker.dir().exists());
}

#[tokio::test]
async fn native_and_mod_require_a_matching_contract_and_both_receipts_on_wake() {
    let (home, handle, _chat, dir) = test_store().await;
    let _guard = TestGrokHomeGuard::set(home.path());
    let store = ParentStore { tx: handle.tx, dir };
    for runtime in ["native", "mod"] {
        let worker = contract(runtime, 2);
        let source = source(&worker);
        assert!(store.revive(&source, "parent").await.is_err());
        let accepted = store.admit(worker.clone(), false).await.unwrap();
        let (data, cut) = child::contract(&worker.dir()).await.unwrap();
        assert_eq!(cut.accepted_through_seq, 2);
        assert_eq!(data, serde_json::to_vec(&worker).unwrap());
        assert_eq!(
            child::receipt(&store.dir, &worker.key("intent"))
                .await
                .unwrap()
                .unwrap(),
            data
        );
        assert!(store.revive(&source, "parent").await.is_err());
        let mut output = result(&worker, "done");
        let receipt = store
            .seal(&accepted, &mut output, Ending::Completed, Some(350))
            .await
            .unwrap();
        assert!(receipt.child_cut.unwrap().accepted_through_seq > 2);
        drop(accepted);
        assert!(store.revive(&source, "other-parent").await.is_err());
        let mut wake = store.revive(&source, "parent").await.unwrap();
        assert_eq!(wake.remaining_ms, Some(350));
        wake.contract.allowed_tools.pop();
        wake.contract.ceiling.permission_ceiling = Some(PermissionMode::Plan.capabilities());
        wake.contract.attempt = "two".into();
        assert!(subset(&wake.contract, &worker));
        let accepted = store.admit(wake.contract, true).await.unwrap();
        store
            .seal(&accepted, &mut output, Ending::Completed, Some(120))
            .await
            .unwrap();
        drop(accepted);
        assert_eq!(child::contract(&worker.dir()).await.unwrap().1, cut);
        let latest = store.revive(&source, "parent").await.unwrap();
        assert_eq!(latest.remaining_ms, Some(120));
        assert_eq!(latest.contract.allowed_tools.len(), 1);
        assert!(!subset(&worker, &latest.contract));
        let mut elevated = latest.contract.clone();
        elevated.ceiling.permission_ceiling = worker.ceiling.permission_ceiling;
        assert!(!subset(&elevated, &latest.contract));
    }
}

#[tokio::test]
async fn lost_parent_owner_never_confirms_admission_or_durable_success() {
    let (home, handle, _chat, dir) = test_store().await;
    let _guard = TestGrokHomeGuard::set(home.path());
    let lost = ParentStore {
        tx: mpsc::unbounded_channel().0,
        dir: dir.clone(),
    };
    let worker = contract("native", 2);
    assert!(lost.admit(worker.clone(), false).await.is_err());
    assert!(!worker.dir().exists());
    let store = ParentStore { tx: handle.tx, dir };
    let accepted = store.admit(worker.clone(), false).await.unwrap();
    let mut output = result(&worker, "done");
    assert!(
        lost.seal(&accepted, &mut output, Ending::Completed, None)
            .await
            .is_err()
    );
    let id = worker.key("terminal");
    assert!(child::receipt(&worker.dir(), &id).await.unwrap().is_some());
    assert!(child::receipt(&store.dir, &id).await.unwrap().is_none());
    assert!(store.revive(&source(&worker), "parent").await.is_err());
    let records = child::receipts(&store.dir).await.unwrap();
    let index = records.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let intent = serde_json::to_vec(&worker).unwrap();
    assert!(
        store
            .reconcile(&worker, b"wrong intent", &index)
            .await
            .is_err()
    );
    assert!(child::receipt(&store.dir, &id).await.unwrap().is_none());
    for _ in 0..2 {
        let terminal = store
            .reconcile(&worker, &intent, &index)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.preview, "done");
    }
    assert_eq!(
        child::receipts(&store.dir)
            .await
            .unwrap()
            .iter()
            .filter(|(k, _)| k == &id)
            .count(),
        1
    );
    let receipt = store
        .seal(&accepted, &mut output, Ending::Completed, None)
        .await
        .unwrap();
    let replay = store
        .seal(&accepted, &mut output, Ending::Completed, None)
        .await
        .unwrap();
    assert_eq!(receipt.child_cut, replay.child_cut);
    output.output = "conflict".into();
    assert!(
        store
            .seal(&accepted, &mut output, Ending::Completed, None)
            .await
            .is_err()
    );
    assert!(store.revive(&source(&worker), "parent").await.is_ok());
}

#[tokio::test]
async fn crash_before_parent_grant_never_authorizes_replay_or_wake() {
    let (home, handle, _chat, dir) = test_store().await;
    let _guard = TestGrokHomeGuard::set(home.path());
    let store = ParentStore { tx: handle.tx, dir };
    let worker = contract("mod", 2);
    let intent = serde_json::to_vec(&worker).unwrap();
    store
        .write(&worker.key("intent"), intent.clone())
        .await
        .unwrap();
    let dir = persistence::ensure_owner_only_session_dir(&worker.info()).unwrap();
    child::create(&dir, intent.clone(), None).await.unwrap();
    let records = child::receipts(&store.dir).await.unwrap();
    let index = records.iter().map(|(k, v)| (k.as_str(), v)).collect();
    assert!(
        store
            .reconcile(&worker, &intent, &index)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        child::receipt(&store.dir, &worker.key("abandoned"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        child::receipt(&store.dir, &worker.key("terminal"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.revive(&source(&worker), "parent").await.is_err());
}

#[tokio::test]
async fn abandoned_outranks_sealed_terminal_in_reconcile_and_gates_settle() {
    let (home, handle, _chat, dir) = test_store().await;
    let _guard = TestGrokHomeGuard::set(home.path());
    let store = ParentStore { tx: handle.tx, dir };

    // Part A: ParentStore::reconcile must honor rank-3 abandoned even when a rank-0 terminal exists.
    let worker = contract("native", 1);
    let accepted = store.admit(worker.clone(), false).await.unwrap();
    let mut out = result(&worker, "ok");
    store
        .seal(&accepted, &mut out, Ending::Completed, None)
        .await
        .unwrap();
    store
        .write(&worker.key("abandoned"), b"3".to_vec())
        .await
        .unwrap();
    let records = child::receipts(&store.dir).await.unwrap();
    let index = records.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let intent = serde_json::to_vec(&worker).unwrap();
    assert!(
        store
            .reconcile(&worker, &intent, &index)
            .await
            .unwrap()
            .is_none(),
        "abandoned rank-3 receipt must dominate rank-0 terminal on reconcile"
    );

    // Part B: Shared abandonment handle aborts ShellCompletionData::settle before writing terminal,
    // folding usage, or dispatching TaskCompleted(rank=0).
    let attempt_id = xai_message_delivery_core::AttemptId::mint(2);
    let mut worker2 = contract("native", 1);
    worker2.child = "child-abandoned-settle".into();
    worker2.attempt = attempt_id.to_string();
    worker2.time_limit_ms = None;
    let accepted2 = store.admit(worker2.clone(), false).await.unwrap();
    let (parent_cmd_tx, mut parent_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let abandoned_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let settle_cancel = tokio_util::sync::CancellationToken::new();
    let mut completion = ShellCompletionData {
        parent_store: Some(store.clone()),
        parent_cmd_tx: Some(parent_cmd_tx),
        attempt_id: Some(attempt_id),
        ..Default::default()
    };
    completion.attach_abandonment_handle(
        std::sync::Arc::clone(&abandoned_flag),
        settle_cancel.clone(),
    );
    {
        let mut state = completion.state.lock();
        state.admission = Some(accepted2);
        state.usage = Some(super::attempt_runner::ChildUsage {
            by_model: Default::default(),
            incomplete: false,
        });
    }
    let ack_task = tokio::spawn(async move {
        if let Some(crate::session::SessionCommand::WorkerLifecycle { observed, .. }) =
            parent_cmd_rx.recv().await
            && let Some(tx) = observed
        {
            let _ = tx.send(());
        }
        parent_cmd_rx
    });
    completion
        .admitted(tokio_util::sync::CancellationToken::new(), None)
        .await;
    let mut parent_cmd_rx = ack_task.await.unwrap();

    // Simulate ShellChildRunner::on_abandoned firing before/during settle.
    abandoned_flag.store(true, std::sync::atomic::Ordering::Release);
    settle_cancel.cancel();

    let mut request = super::super::tests::auto_wake_test_request(&worker2.child);
    request.parent_session_id = worker2.parent.clone();
    let mut res = result(&worker2, "late completed output");
    let err = completion
        .settle(&request, Ending::Completed, &mut res)
        .await;
    assert!(err.is_err(), "abandoned attempt must fail settle");
    assert!(
        child::receipt(&store.dir, &worker2.key("terminal"))
            .await
            .unwrap()
            .is_none(),
        "abandoned settle must not write rank-0 terminal receipt"
    );
    assert!(
        !completion.state.lock().sealed,
        "abandoned settle must not mark sealed"
    );
    assert!(
        parent_cmd_rx.try_recv().is_err(),
        "abandoned settle must not fold usage or fire TaskCompleted(rank=0)"
    );
}

#[test]
fn cold_revive_subset_rejects_mutated_team_contract_scope_role_or_topology() {
    let mut original = contract("native", 2);
    original.team_id = Some("team-alpha".into());
    original.team_role = Some("reviewer".into());
    original.topology_mode = Some("hub_and_spoke".into());

    let same = original.clone();
    assert!(subset(&same, &original));

    let mut wrong_team = original.clone();
    wrong_team.team_id = Some("team-beta".into());
    assert!(!subset(&wrong_team, &original));

    let mut wrong_role = original.clone();
    wrong_role.team_role = Some("lead".into());
    assert!(!subset(&wrong_role, &original));

    let mut wrong_topology = original.clone();
    wrong_topology.topology_mode = Some("peer_mesh".into());
    assert!(!subset(&wrong_topology, &original));

    // F-34: Team members must preserve exact depth on cold-revive (no depth bump).
    let mut bumped_depth = original.clone();
    bumped_depth.depth = original.depth + 1;
    assert!(!subset(&bumped_depth, &original));
}
