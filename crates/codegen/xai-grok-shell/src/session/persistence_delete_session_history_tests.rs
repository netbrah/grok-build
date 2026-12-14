use super::{DeleteSessionError, SessionDeletion, classify_remote_delete};
use crate::remote::client::BackendError;

#[test]
fn remote_ok_reports_removed() {
    assert!(
        classify_remote_delete(Ok(())).unwrap(),
        "a 2xx delete must report that a remote copy was removed"
    );
}

#[test]
fn remote_404_is_treated_as_already_deleted() {
    let removed = classify_remote_delete(Err(BackendError::RequestFailed {
        status: 404,
        body: "not found".into(),
    }))
    .expect("a 404 means the remote copy is gone — deletion must stay idempotent");
    assert!(
        !removed,
        "a 404 must report that nothing was removed remotely"
    );
}

#[test]
fn remote_non_404_request_failure_aborts() {
    let res = classify_remote_delete(Err(BackendError::RequestFailed {
        status: 500,
        body: "boom".into(),
    }));
    assert!(matches!(res, Err(DeleteSessionError::Remote(_))));
}

#[test]
fn remote_auth_failure_aborts() {
    let res = classify_remote_delete(Err(BackendError::Auth("denied".into())));
    assert!(matches!(res, Err(DeleteSessionError::Remote(_))));
}

#[test]
fn any_removed_reflects_either_location() {
    assert!(!SessionDeletion::default().any_removed());
    assert!(
        SessionDeletion {
            local_removed: true,
            remote_removed: false,
        }
        .any_removed()
    );
    assert!(
        SessionDeletion {
            local_removed: false,
            remote_removed: true,
        }
        .any_removed(),
        "a remote-only delete must count as removed"
    );
}

/// Remote-delete fixture: the loopback mock backend plus a client pointed at it with test auth.
/// No grok home and no local session are involved, so nothing here can reach the real home.
struct RemoteDelete {
    mock: crate::remote::pull::tests::MockBackendServer,
    client: crate::remote::client::BackendClient,
    sid: String,
    auth_manager: std::sync::Arc<xai_grok_login::AuthManager>,
    _auth_dir: tempfile::TempDir,
}

impl RemoteDelete {
    async fn start(session: &str, remote_row: bool) -> Self {
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
        let mock = crate::remote::pull::tests::MockBackendServer::start().await;
        let auth_dir = tempfile::tempdir().unwrap();
        let auth_manager = pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
        let client = crate::remote::client::BackendClient::with_base_url(mock.url())
            .with_auth_manager(auth_manager.clone());
        if remote_row {
            mock.seed(session, serde_json::json!({ "cwd": "/test", "title": "t" }));
        }
        Self {
            mock,
            client,
            sid: session.to_owned(),
            auth_manager,
            _auth_dir: auth_dir,
        }
    }

    async fn delete(&self) -> Result<bool, DeleteSessionError> {
        super::delete_remote_session(&self.client, &self.sid).await
    }
}

use crate::remote::pull::tests::MockDeleteRoute::{Data, Row};

fn is_request_failed(res: &Result<bool, DeleteSessionError>, want: u16) -> bool {
    matches!(
        res,
        Err(DeleteSessionError::Remote(BackendError::RequestFailed { status, .. })) if *status == want
    )
}

/// The live probe showed DELETE /sessions/{id}/data answers 200 and leaves the row readable; only DELETE /sessions/{id} removes it.
#[tokio::test]
async fn full_delete_removes_the_remote_row_after_its_data() {
    let fx = RemoteDelete::start("sdr-full", true).await;
    assert!(fx.mock.row_readable(&fx.sid), "precondition: the row exists");
    let removed = fx.delete().await.expect("a full delete succeeds");
    assert_eq!(
        fx.mock.delete_calls(&fx.sid),
        vec![Data, Row],
        "a full delete clears the data first, then removes the row"
    );
    assert!(
        !fx.mock.row_readable(&fx.sid),
        "the session row must not stay readable after a full delete"
    );
    assert!(removed);
}

/// A 404 on the data call (the data is already gone, e.g. an earlier delete that only cleared data) must not skip the row: that orphan row is exactly the bug.
#[tokio::test]
async fn data_404_still_removes_the_orphan_row() {
    let fx = RemoteDelete::start("sdr-data404", true).await;
    fx.mock.fail_delete(Data, &fx.sid, Some(404));
    let removed = fx.delete().await.expect("a data 404 means already deleted");
    assert_eq!(fx.mock.delete_calls(&fx.sid), vec![Data, Row]);
    assert!(!fx.mock.row_readable(&fx.sid));
    assert!(removed, "the row was removed, so a remote copy was removed");
}

#[tokio::test]
async fn row_404_after_data_delete_counts_as_deleted() {
    let fx = RemoteDelete::start("sdr-row404", true).await;
    fx.mock.fail_delete(Row, &fx.sid, Some(404));
    let removed = fx.delete().await.expect("a row 404 means already deleted");
    assert_eq!(fx.mock.delete_calls(&fx.sid), vec![Data, Row]);
    assert!(removed, "the data call removed a remote copy");
}

#[tokio::test]
async fn both_404_is_already_deleted_not_an_error() {
    let fx = RemoteDelete::start("sdr-both404", false).await;
    let removed = fx.delete().await.expect("nothing remote is not a failure");
    assert_eq!(fx.mock.delete_calls(&fx.sid), vec![Data, Row]);
    assert!(
        !removed,
        "a 404 on both calls reports that nothing was removed remotely"
    );
}

#[tokio::test]
async fn data_failure_surfaces_and_skips_the_row() {
    for status in [500u16, 403] {
        let fx = RemoteDelete::start(&format!("sdr-data{status}"), true).await;
        fx.mock.fail_delete(Data, &fx.sid, Some(status));
        let res = fx.delete().await;
        assert!(
            is_request_failed(&res, status),
            "a {status} on the data call surfaces: {res:?}"
        );
        assert_eq!(
            fx.mock.delete_calls(&fx.sid),
            vec![Data],
            "the row is not touched while the data delete is failing"
        );
        assert!(fx.mock.row_readable(&fx.sid));
    }
}

#[tokio::test]
async fn row_failure_surfaces_and_a_retry_completes() {
    for status in [500u16, 403] {
        let fx = RemoteDelete::start(&format!("sdr-row{status}"), true).await;
        fx.mock.fail_delete(Row, &fx.sid, Some(status));
        let res = fx.delete().await;
        assert!(
            is_request_failed(&res, status),
            "a {status} on the row call surfaces: {res:?}"
        );
        assert_eq!(fx.mock.delete_calls(&fx.sid), vec![Data, Row]);
        assert!(fx.mock.row_readable(&fx.sid), "the row survived the failed call");

        fx.mock.fail_delete(Row, &fx.sid, None);
        let removed = fx.delete().await.expect("the retry completes");
        assert!(removed);
        assert!(!fx.mock.row_readable(&fx.sid));
    }
}

/// The public delete (CLI and TUI both end here) reaches both routes for a remote-only session, and a remote failure aborts it.
/// The cwd names a workspace with no local sessions, so no local state is touched.
#[tokio::test]
#[serial_test::serial]
async fn delete_session_history_removes_the_remote_row_end_to_end() {
    let fx = RemoteDelete::start("sdr-e2e", true).await;
    let _backend = crate::remote::client::TestBackendBaseUrlGuard::set(fx.mock.url());
    let deletion = super::delete_session_history(
        &fx.sid,
        Some("/sdr-no-local-sessions"),
        true,
        fx.auth_manager.clone(),
        None,
    )
    .await
    .expect("a remote-only delete succeeds");
    assert_eq!(fx.mock.delete_calls(&fx.sid), vec![Data, Row]);
    assert!(!fx.mock.row_readable(&fx.sid));
    assert!(deletion.remote_removed && !deletion.local_removed);

    let fx = RemoteDelete::start("sdr-e2e-fail", true).await;
    let _backend = crate::remote::client::TestBackendBaseUrlGuard::set(fx.mock.url());
    fx.mock.fail_delete(Row, &fx.sid, Some(500));
    let res = super::delete_session_history(
        &fx.sid,
        Some("/sdr-no-local-sessions"),
        true,
        fx.auth_manager.clone(),
        None,
    )
    .await;
    assert!(
        matches!(res, Err(DeleteSessionError::Incomplete(ref inner)) if matches!(inner.as_ref(), DeleteSessionError::Remote(_))),
        "a row failure aborts the delete: {res:?}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn local_only_delete_makes_no_remote_calls() {
    let fx = RemoteDelete::start("sdr-local", true).await;
    let _backend = crate::remote::client::TestBackendBaseUrlGuard::set(fx.mock.url());
    let deletion = super::delete_session_history(
        &fx.sid,
        Some("/sdr-no-local-sessions"),
        false,
        fx.auth_manager.clone(),
        None,
    )
    .await
    .expect("a local-only delete succeeds");
    assert!(fx.mock.delete_calls(&fx.sid).is_empty());
    assert!(!deletion.remote_removed);
    assert!(fx.mock.row_readable(&fx.sid), "needs_remote=false never touches the backend");
}
