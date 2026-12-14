//! R-pr80-fence tests on the loopback mock backend, which creates a session on any PUT or POST to an unknown id
//! (bk0, the real backend's behavior per HANDOFF-el-deleted-write-probe.md). No live calls.

use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol as acp;

use crate::remote::client::BackendClient;
use crate::remote::pull::tests::MockBackendServer;
use crate::session::export::ExportedMetadata;
use crate::session::persistence::TestGrokHomeGuard;

struct Fx {
    mock: MockBackendServer,
    client: BackendClient,
    auth: Arc<xai_grok_login::AuthManager>,
    sid: String,
    home: tempfile::TempDir,
    _backend: crate::remote::client::TestBackendBaseUrlGuard,
    _home_guard: TestGrokHomeGuard,
    _auth_dir: tempfile::TempDir,
}

async fn fx(sid: &str) -> Fx {
    use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
    let home = tempfile::tempdir().unwrap();
    let home_guard = TestGrokHomeGuard::set(home.path());
    let mock = MockBackendServer::start().await;
    let backend = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
    let auth_dir = tempfile::tempdir().unwrap();
    let auth = pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
    let client = BackendClient::with_base_url(mock.url()).with_auth_manager(auth.clone());
    mock.seed(sid, serde_json::json!({ "cwd": "/test", "title": "t" }));
    Fx {
        mock,
        client,
        auth,
        sid: sid.to_owned(),
        home,
        _backend: backend,
        _home_guard: home_guard,
        _auth_dir: auth_dir,
    }
}

impl Fx {
    async fn delete(&self) -> Result<crate::session::persistence::SessionDeletion, crate::session::persistence::DeleteSessionError> {
        crate::session::persistence::delete_session_history(
            &self.sid,
            Some("/sdr-tombstone-no-local"),
            true,
            self.auth.clone(),
            None,
        )
        .await
    }

    fn sync(&self) -> crate::remote::sync::RemoteSync {
        crate::remote::sync::RemoteSync::new(
            self.sid.clone(),
            metadata(),
            BackendClient::with_base_url(self.mock.url()).with_auth_manager(self.auth.clone()),
        )
    }

    /// A second process's delete: only the marker file, never this process's cache.
    fn write_marker_as_other_process(&self) {
        let path = super::marker_path_in(self.home.path(), &self.sid);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"").unwrap();
    }

    fn assert_no_write_after_row_delete(&self, what: &str) {
        let late = self.mock.writes_after_row_delete(&self.sid);
        println!("PR80_FENCE {what} log={:?} late={late:?}", self.mock.write_log(&self.sid));
        assert!(late.is_empty(), "{what}: no POST or PUT may follow the row delete, saw {late:?}");
        assert!(!self.mock.row_readable(&self.sid), "{what}: the deleted row stays gone");
    }
}

fn metadata() -> ExportedMetadata {
    serde_json::from_value(serde_json::json!({ "cwd": "/test", "title": "t" })).unwrap()
}

fn note(sid: &str, text: &str) -> acp::SessionNotification {
    acp::SessionNotification::new(
        acp::SessionId::new(sid.to_owned()),
        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
            acp::TextContent::new(text),
        ))),
    )
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// R-pr80-fence (mut_checkEnq): a save held before its send, released after the delete, is checked at send time and dropped.
#[tokio::test]
async fn held_save_released_after_delete_is_dropped() {
    let fx = fx("pr80-held").await;
    let gate = crate::remote::client::test_send_gate::arm(&fx.sid);
    let sync = fx.sync();
    sync.queue(note(&fx.sid, "before delete"));
    sync.flush();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while gate.arrived() == 0 {
        assert!(tokio::time::Instant::now() < deadline, "the save reached the send gate");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fx.delete().await.expect("delete succeeds");
    crate::remote::client::test_send_gate::release(&fx.sid);
    settle().await;
    fx.assert_no_write_after_row_delete("held save");
}

/// R-pr80-fence: the exit flush the persistence actor queues without joining the sync task is dropped after a delete.
#[tokio::test]
async fn exit_flush_after_delete_is_dropped() {
    let fx = fx("pr80-exit").await;
    let sync = fx.sync();
    settle().await;
    fx.delete().await.expect("delete succeeds");
    sync.queue(note(&fx.sid, "exit flush"));
    sync.flush();
    drop(sync);
    settle().await;
    fx.assert_no_write_after_row_delete("exit flush");
}

/// R-pr80-fence (ts_mark, second process): a writer that never saw the delete in-process is fenced by the marker alone.
#[tokio::test]
async fn second_process_marker_only_drops_writes() {
    let fx = fx("pr80-proc2").await;
    fx.write_marker_as_other_process();
    let sync = fx.sync();
    sync.queue(note(&fx.sid, "other process"));
    sync.flush();
    sync.set_manual_title("renamed".into());
    settle().await;
    assert_eq!(fx.mock.save_count(&fx.sid), 0, "no POST /data for a tombstoned id");
    assert_eq!(fx.mock.upsert_count(&fx.sid), 0, "no PUT for a tombstoned id");
}

/// R-pr80-fence (_bc): the writers outside sync_task are dropped too. Each call is the exact client call that writer makes.
#[tokio::test]
async fn bypass_writers_are_dropped() {
    let fx = fx("pr80-bypass").await;
    fx.write_marker_as_other_process();
    let meta = metadata();
    // dormant rename and unpin (session_admin.rs save_session_data_value with carried metadata)
    let rename = fx
        .client
        .save_session_data_value(&fx.sid, &[], Some(serde_json::json!({ "cwd": "/test", "title": "r" })))
        .await;
    assert!(rename.is_err(), "dormant rename/unpin POST is refused: {rename:?}");
    // fork registration (fork.rs upsert_session) and the share upsert (share.rs share_session[_with_metadata])
    let upsert = fx.client.upsert_session(&fx.sid, &meta, "agent").await;
    assert!(upsert.is_err(), "fork registration / share PUT is refused: {upsert:?}");
    // share link (share.rs create_share_link)
    let link = fx.client.create_share_link(&fx.sid).await;
    assert!(link.is_err(), "share link POST is refused: {}", link.is_ok());
    assert_eq!(fx.mock.save_count(&fx.sid), 0);
    assert_eq!(fx.mock.upsert_count(&fx.sid), 0);
}

/// R-pr80-fence (mut_noRefImport): x.ai/session/import refuses a tombstoned id with invalid_params.
#[tokio::test]
async fn import_refuses_a_deleted_id() {
    let fx = fx("0193b0c0-0000-7000-8000-00000000d001").await;
    fx.write_marker_as_other_process();
    let params = serde_json::json!({ "sessionId": fx.sid, "cwd": "/test", "state": { "summary": {} } });
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    let err = crate::extensions::session_state::handle_import(&acp::ExtRequest::new(
        "x.ai/session/import",
        Arc::from(raw),
    ))
    .await
    .expect_err("import of a deleted id is refused");
    println!("PR80_FENCE import err={err:?}");
    assert_eq!(err.code, acp::Error::invalid_params().code);
    assert!(format!("{err:?}").contains("was deleted"), "{err:?}");
}

/// R-pr80-fence: a failed marker write aborts the delete before any remote call (fail closed).
#[tokio::test]
async fn marker_write_failure_aborts_with_zero_remote_calls() {
    let fx = fx("pr80-markfail").await;
    super::fail_next_mark();
    let res = fx.delete().await;
    assert!(res.is_err(), "the delete fails when the tombstone cannot be written: {res:?}");
    assert!(fx.mock.delete_calls(&fx.sid).is_empty(), "no remote delete was sent");
    assert!(fx.mock.write_log(&fx.sid).is_empty(), "no remote call at all");
    assert!(fx.mock.row_readable(&fx.sid));
    assert!(!super::is_deleted(&fx.sid));
}

/// R-pr80-fence D2: a write that passed the check, got a 401 and waited for the token refresh is re-checked before the 401 resend.
#[tokio::test]
async fn tombstone_during_token_refresh_stops_the_401_resend() {
    let fx = fx("pr80-d2").await;
    fx.mock.unauthorized_once(&fx.sid);
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    struct HoldRefresher {
        started: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        go: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    #[async_trait::async_trait]
    impl xai_grok_login::refresh::TokenRefresher for HoldRefresher {
        async fn refresh(&self, _r: xai_grok_login::manager::RefreshReason) -> xai_grok_login::refresh::RefreshOutcome {
            let _ = self.started.lock().unwrap().send(());
            let _ = self.go.lock().unwrap().recv_timeout(Duration::from_secs(10));
            xai_grok_login::refresh::RefreshOutcome::Success(Box::new(xai_grok_login::GrokAuth {
                key: "fresh".into(),
                auth_mode: xai_grok_login::AuthMode::Oidc,
                create_time: chrono::Utc::now(),
                user_id: "u".into(),
                refresh_token: Some("rt-new".into()),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                ..xai_grok_login::GrokAuth::test_default()
            }))
        }
    }
    fx.auth.hot_swap(xai_grok_login::GrokAuth {
        key: "stale".into(),
        auth_mode: xai_grok_login::AuthMode::Oidc,
        create_time: chrono::Utc::now() - chrono::Duration::hours(2),
        user_id: "u".into(),
        refresh_token: Some("rt-stale".into()),
        expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        ..xai_grok_login::GrokAuth::test_default()
    });
    fx.auth.set_refresher(Arc::new(HoldRefresher {
        started: std::sync::Mutex::new(started_tx),
        go: std::sync::Mutex::new(go_rx),
    }));
    let client = BackendClient::with_base_url(fx.mock.url()).with_auth_manager(fx.auth.clone());
    let meta = metadata();
    let sid = fx.sid.clone();
    let send = tokio::spawn(async move { client.upsert_session(&sid, &meta, "agent").await });
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("the 401 started the token refresh");
    fx.delete().await.expect("delete succeeds during the refresh");
    go_tx.send(()).unwrap();
    let res = send.await.unwrap();
    let puts = fx.mock.upsert_count(&fx.sid);
    println!("PR80_FENCE d2 res={res:?} puts={puts} log={:?}", fx.mock.write_log(&fx.sid));
    assert_eq!(puts, 0, "the resent PUT must not land after the delete");
}

/// R-pr80-fence fail-closed: when the marker dir cannot be read (here it is a file, so the lookup fails with ENOTDIR), the id counts as deleted.
#[tokio::test]
async fn unreadable_marker_dir_counts_as_deleted() {
    let fx = fx("pr80-unreadable").await;
    std::fs::write(fx.home.path().join("deleted-sessions"), b"not a directory").unwrap();
    let deleted = super::is_deleted(&fx.sid);
    let sync = fx.sync();
    sync.queue(note(&fx.sid, "unreadable"));
    sync.flush();
    settle().await;
    println!("PR80_FENCE unreadable deleted={deleted} saves={}", fx.mock.save_count(&fx.sid));
    assert!(deleted, "an unreadable marker dir counts as deleted");
    assert_eq!(fx.mock.save_count(&fx.sid), 0, "writes are dropped");
}

