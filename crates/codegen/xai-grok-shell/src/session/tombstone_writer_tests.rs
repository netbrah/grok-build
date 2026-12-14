//! R-pr80-fence: the persistence-side bypass writers (init_remote_sync, try_pull_from_remote) refuse a tombstoned id.
//! Mock backend only. Kept in its own file so the anchored ranges in persistence.rs do not move.

use super::*;
use crate::remote::pull::tests::MockBackendServer;

struct Fx {
    mock: MockBackendServer,
    auth: Arc<xai_grok_login::AuthManager>,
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
    mock.seed(sid, serde_json::json!({ "cwd": "/test", "title": "t" }));
    let marker = crate::session::tombstone::marker_path_in(home.path(), sid);
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, b"").unwrap();
    Fx { mock, auth, home, _backend: backend, _home_guard: home_guard, _auth_dir: auth_dir }
}

fn info(sid: &str) -> Info {
    Info { id: acp::SessionId::new(sid.to_owned()), cwd: "/test".to_string() }
}

/// R-pr80-fence (_bc, init): a resumed tombstoned session gets no writeback writer, so it can never PUT or POST.
#[tokio::test]
async fn init_remote_sync_builds_no_writer_for_a_deleted_id() {
    let fx = fx("pr80-init").await;
    let summary = Summary::new(&info("pr80-init"), acp::ModelId::new("test-model")).unwrap();
    let sync = init_remote_sync(&summary, StorageMode::Writeback, Some(fx.auth.clone()), None)
        .expect("init does not error");
    let built = sync.is_some();
    if let Some(sync) = sync {
        sync.set_manual_title("after delete".into());
        sync.flush();
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let writes = fx.mock.write_log("pr80-init");
    println!("PR80_FENCE init built={built} writes={writes:?} home={}", fx.home.path().exists());
    assert!(!built, "no writer for a tombstoned id");
    assert!(writes.is_empty(), "0 writes, saw {writes:?}");
}

/// R-pr80-fence (mut_noRefPull): resume-by-pull does not hydrate a tombstoned id, and makes no remote call.
#[tokio::test]
async fn try_pull_from_remote_refuses_a_deleted_id() {
    let fx = fx("pr80-pull").await;
    let client = crate::remote::BackendClient::with_base_url(fx.mock.url()).with_auth_manager(fx.auth.clone());
    let pulled = try_pull_from_remote(&info("pr80-pull"), &client).await;
    let reads = fx.mock.read_calls("pr80-pull");
    let writes = fx.mock.write_log("pr80-pull");
    println!("PR80_FENCE pull pulled={} reads={reads} writes={writes:?}", pulled.is_some());
    assert!(pulled.is_none(), "a tombstoned id is not hydrated");
    assert_eq!(reads, 0, "no GET for a tombstoned id");
    assert!(writes.is_empty());
}

/// Like fx, but without a marker, and with a local session dir so a delete has local work to do.
async fn fx_live(sid: &str) -> Fx {
    use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
    let home = tempfile::tempdir().unwrap();
    let home_guard = TestGrokHomeGuard::set(home.path());
    let mock = MockBackendServer::start().await;
    let backend = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
    let auth_dir = tempfile::tempdir().unwrap();
    let auth = pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
    mock.seed(sid, serde_json::json!({ "cwd": "/test", "title": "t" }));
    Fx { mock, auth, home, _backend: backend, _home_guard: home_guard, _auth_dir: auth_dir }
}

impl Fx {
    async fn delete(&self) -> Result<SessionDeletion, DeleteSessionError> {
        delete_session_history("pr80-d1", Some("/sdr-tombstone-no-local"), true, self.auth.clone(), None).await
    }
}

fn metadata() -> crate::session::export::ExportedMetadata {
    serde_json::from_value(serde_json::json!({ "cwd": "/test", "title": "t" })).unwrap()
}

/// R-pr80-fence D1: a remote delete that fails after the marker leaves the id fenced; the error says so, writes stay dropped, and a retry finishes the delete.
#[tokio::test]
async fn aborted_delete_after_marker_reports_incomplete_and_a_retry_finishes_it() {
    use crate::session::persistence::DeleteSessionError;
    let fx = fx_live("pr80-d1").await;
    fx.mock.fail_delete(crate::remote::pull::tests::MockDeleteRoute::Data, "pr80-d1", Some(500));
    let res = fx.delete().await;
    let msg = res.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
    println!("PR80_FENCE d1 err={msg:?}");
    assert!(res.is_err(), "the injected remote failure aborts the delete");
    assert!(crate::session::tombstone::is_deleted("pr80-d1"), "the marker was written before the remote delete");
    assert!(
        msg.contains("marked deleted")
            && msg.contains("incomplete")
            && msg.contains("retry"),
        "D1: the error says the session is marked deleted but the delete is incomplete and a retry finishes it: {msg:?}"
    );
    // writes are still dropped while the delete is incomplete
    let client = crate::remote::BackendClient::with_base_url(fx.mock.url()).with_auth_manager(fx.auth.clone());
    let w = client.upsert_session("pr80-d1", &metadata(), "agent").await;
    assert!(w.is_err() && fx.mock.upsert_count("pr80-d1") == 0, "writes to the fenced id are dropped: {w:?}");
    // retry, twice: idempotent
    fx.mock.fail_delete(crate::remote::pull::tests::MockDeleteRoute::Data, "pr80-d1", None);
    fx.delete().await.expect("the retry finishes the delete");
    fx.delete().await.expect("a second retry is idempotent");
    assert!(!fx.mock.row_readable("pr80-d1"), "the row is gone after the retry");
}

/// R-pr80-fence D3: a user-facing load/resume of a tombstoned id fails with a session-deleted error, not not-found,
/// while the background pull still returns None.
#[tokio::test]
async fn load_of_a_deleted_id_fails_with_session_deleted() {
    let fx = fx("pr80-d3").await;
    let client = crate::remote::BackendClient::with_base_url(fx.mock.url()).with_auth_manager(fx.auth.clone());
    let pulled = try_pull_from_remote(&info("pr80-d3"), &client).await;
    assert!(pulled.is_none(), "background pull stays None");
    let deps = SessionDeps {
        sampling_client: crate::sampling::Client::new(xai_grok_sampler::SamplerConfig::default()).unwrap(),
        storage_mode: StorageMode::Writeback,
        auth_manager: Some(fx.auth.clone()),
        relay_sync: None,
        gateway: None,
        session_summary_model: "test".into(),
        registry_title_sync: None,
        search_index: crate::session::storage::search::SharedSearchIndex::never_indexed(),
        session_kind: None,
    };
    let res = load_light(&info("pr80-d3"), Some(&client), false, deps).await;
    let err = res.err().expect("loading a deleted id fails");
    println!("PR80_FENCE d3 kind={:?} err={err}", err.kind());
    assert!(err.to_string().contains("was deleted"), "session-deleted error, got {err:?}");
    assert_ne!(err.kind(), std::io::ErrorKind::NotFound, "not a plain not-found");
}

