//! R-pr80-fence: agent entry points refuse a tombstoned id with invalid_params (session/new, x.ai/session/fork).

use super::*;

fn tombstone_in(home: &std::path::Path, sid: &str) {
    let marker = crate::session::tombstone::marker_path_in(home, sid);
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, b"").unwrap();
}

fn assert_refused(what: &str, err: &acp::Error) {
    println!("PR80_FENCE {what} err={err:?}");
    assert_eq!(err.code, acp::Error::invalid_params().code, "{what}: {err:?}");
    assert!(format!("{err:?}").contains("was deleted"), "{what}: {err:?}");
}

/// R-pr80-fence (mut_noRefNew): session/new with a caller _meta.sessionId that was deleted is refused.
#[tokio::test]
async fn session_new_refuses_a_deleted_caller_id() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let home = tempfile::tempdir().unwrap();
            let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
            let cwd = tempfile::tempdir().unwrap();
            let agent = build_minimal_agent_for_tests();
            agent.set_auth_method(acp::AuthMethodId::new("cached_token"));
            let init = acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
                acp::ClientCapabilities::new()
                    .fs(acp::FileSystemCapabilities::new())
                    .terminal(false),
            );
            agent.initialize_request.set(init).unwrap();
            let sid = uuid::Uuid::now_v7().to_string();
            tombstone_in(home.path(), &sid);
            let meta = serde_json::json!({ "sessionId": sid, "modelId": "test-model" })
                .as_object()
                .cloned();
            let res = agent
                .new_session_inner(acp::NewSessionRequest::new(cwd.path().to_path_buf()).meta(meta))
                .await;
            let err = match res {
                Ok(r) => panic!("session/new reused a deleted id: {:?}", r.session_id),
                Err(e) => e,
            };
            assert_refused("session/new", &err);
        })
        .await;
}

/// R-pr80-fence (mut_noRefFork): a fork that names a deleted id as its new_session_id is refused.
#[tokio::test]
async fn fork_refuses_a_deleted_new_session_id() {
    use acp::Agent as _;
    let home = tempfile::tempdir().unwrap();
    let _home = crate::session::persistence::TestGrokHomeGuard::set(home.path());
    let agent = build_minimal_agent_for_tests();
    let sid = uuid::Uuid::now_v7().to_string();
    tombstone_in(home.path(), &sid);
    let params = serde_json::json!({
        "sourceSessionId": uuid::Uuid::now_v7().to_string(),
        "sourceCwd": "/test",
        "newCwd": "/test",
        "newSessionId": sid,
    });
    let err = agent
        .ext_method(acp::ExtRequest::new(
            "x.ai/session/fork",
            std::sync::Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
        ))
        .await
        .expect_err("fork into a deleted id is refused");
    assert_refused("fork", &err);
}
