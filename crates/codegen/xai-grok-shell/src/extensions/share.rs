//! `x.ai/share_session` extension handler.
//!
//! Loads a local session, exports it, uploads the message payload to cloud storage via a signed URL, and asks the backend for a public share URL.
//! The signed URL lets large sessions bypass the proxy/backend body-size limits.
//! Best-effort metadata upload is fire-and-forget on the spawned task.

use agent_client_protocol as acp;

use super::{ExtResult, parse_params, to_raw_response};
use crate::agent::MvpAgent;
use crate::remote::client::BackendClient;
use crate::session::export::{ExportedMessage, ExportedSession};
use crate::session::info::Info as SessionInfo;
use crate::session::persistence::list_summaries;
use crate::session::share::{ShareSessionRequest, ShareSessionResponse};
use crate::upload::trace::{SessionMetadataType, upload_session_metadata};
use xai_grok_telemetry::id::agent_id;

#[tracing::instrument(skip_all, fields(method = %args.method))]
pub async fn handle(agent: &MvpAgent, args: &acp::ExtRequest) -> ExtResult {
    match args.method.as_ref() {
        "x.ai/share_session" => {
            tracing::info!("handling share session request");
            handle_share_session(agent, args).await
        }
        _ => Err(acp::Error::method_not_found()),
    }
}

async fn handle_share_session(agent: &MvpAgent, args: &acp::ExtRequest) -> ExtResult {
    let request: ShareSessionRequest = parse_params(args)?;

    let auth = require_xai_auth_for_share(&agent.auth_manager)?;

    // Remote settings / feature-flag gate: sharing_enabled defaults to false and is only enabled for eligible accounts
    let sharing_enabled = agent
        .cfg
        .borrow()
        .remote_settings
        .as_ref()
        .and_then(|rs| rs.sharing_enabled)
        .unwrap_or(false)
        || no_network::engaged();
    if !sharing_enabled {
        return Err(
            acp::Error::invalid_params().data("Session sharing is not available for your account.")
        );
    }

    // Only block for ZDR teams (hard data-retention policy), not for coding-data-retention opt-out; sharing is user-initiated
    if auth.is_zdr_team() {
        return Err(acp::Error::invalid_params()
            .data("Session sharing is disabled for your team's data retention policy"));
    }

    // Find session info by searching through summaries
    let summaries = list_summaries(None).await.map_err(|e| {
        acp::Error::internal_error().data(format!("Failed to list sessions: {}", e))
    })?;

    let summary = summaries
        .iter()
        .find(|s| s.info.id.0.as_ref() == request.session_id.as_str())
        .ok_or_else(|| acp::Error::resource_not_found(Some("Session not found".into())))?;

    // Get turn number from the summary we already loaded
    let current_turn = summary.next_trace_turn.saturating_sub(1);

    let info = SessionInfo {
        id: acp::SessionId::new(request.session_id.clone()),
        cwd: summary.info.cwd.clone(),
    };

    let exported = ExportedSession::from_local_session(&info)
        .await
        .map_err(|e| acp::Error::internal_error().data(format!("Failed to load session: {}", e)))?;

    if exported.messages.is_empty() {
        return Err(acp::Error::invalid_params().data("No messages to share yet"));
    }

    // Obtain trace context once; used for the signed URL upload and then moved into the spawned metadata task
    let trace_context = if no_network::engaged() {
        None
    } else {
        agent.get_trace_context(&info, current_turn).await
    };

    // Upload session data to cloud storage via signed URL so large sessions don't hit the 413 body-size limit on the backend API
    if let Some(ref ctx) = trace_context {
        upload_share_data_to_gcs(
            &request.session_id,
            &exported.messages,
            &ctx.gcs_config,
            Some(agent.auth_manager.clone()),
        )
        .await;
    }

    // Resident session (latch replace-safety R1): the live RemoteSync does the upsert+save with its own metadata,
    // inside its FIFO; the disk-built metadata above would replace the live nativeFormLatch with a stale one.
    // A resident session without a RemoteSync (Local/ZDR) has no live remote writer and takes the direct path.
    if let Some(share_url) = share_through_resident_sync(agent, &request.session_id, &exported).await? {
        if let Some(mut ctx) = trace_context {
            ctx.gcs_config.gcs_prefix = None;
            tokio::spawn(async move {
                upload_session_metadata(&ctx, SessionMetadataType::Share).await;
            });
        }
        return to_raw_response(&ShareSessionResponse { share_url });
    }

    // Upload to backend and get share URL.
    // The `save_session_data` call may fail with 413 for very large sessions; that is acceptable because the data is already in cloud storage
    let client = BackendClient::new().with_auth_manager(agent.auth_manager.clone());
    let agent_id = agent_id();
    // Dormant writeback session (latch replace-safety R2/R3, Ruling R-8.1a): carry the remote latch through
    // instead of replacing it with the local copy. A failed remote read sends no metadata write and errors out.
    // Resident sessions without a RemoteSync and Local-storage sessions have no live remote writer and keep the
    // direct path unchanged.
    let carried = if agent.is_writeback_storage()
        && agent
            .resident_handle(&acp::SessionId::new(request.session_id.clone()))
            .is_none()
    {
        let body = crate::remote::latch_carry::metadata_with_remote_latch(
            &client,
            &request.session_id,
            &exported.metadata,
        )
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to read remote metadata for share");
            acp::Error::internal_error().data(format!(
                "Failed to share session: remote metadata unreadable: {}",
                e
            ))
        })?;
        Some(body)
    } else {
        None
    };
    let share_url = match carried {
        Some(body) => {
            client
                .share_session_with_metadata(&exported, Some(body), &agent_id)
                .await
        }
        None => client.share_session(&exported, &agent_id).await,
    }
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to share session with backend");
            acp::Error::internal_error().data(format!("Failed to share session: {}", e))
        })?;

    // Upload share metadata to cloud storage (best-effort, fire-and-forget).
    if let Some(mut ctx) = trace_context {
        ctx.gcs_config.gcs_prefix = None;
        tokio::spawn(async move {
            upload_session_metadata(&ctx, SessionMetadataType::Share).await;
        });
    }

    let response = ShareSessionResponse { share_url };
    to_raw_response(&response)
}

/// `Ok(None)`: not resident, or resident without a RemoteSync; the caller shares directly.
async fn share_through_resident_sync(
    agent: &MvpAgent,
    session_id: &str,
    exported: &ExportedSession,
) -> Result<Option<String>, acp::Error> {
    let Some(handle) = agent.resident_handle(&acp::SessionId::new(session_id.to_owned())) else {
        return Ok(None);
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    if handle
        .persistence_tx
        .send(crate::session::persistence::PersistenceMsg::ShareToBackend {
            messages: exported.messages.clone(),
            respond_to: tx,
        })
        .is_err()
    {
        return Ok(None);
    }
    let Ok(Some(synced)) = rx.await else {
        return Ok(None);
    };
    let share_error = |e: String| {
        tracing::error!(error = %e, "Failed to share session with backend");
        acp::Error::internal_error().data(format!("Failed to share session: {}", e))
    };
    synced
        .await
        .map_err(|_| share_error("writeback sync task has stopped".to_owned()))?
        .map_err(share_error)?;
    let client = BackendClient::new().with_auth_manager(agent.auth_manager.clone());
    let link = client
        .create_share_link(session_id)
        .await
        .map_err(|e| share_error(e.to_string()))?;
    Ok(Some(crate::remote::client::share_url(&link.permission_id)))
}

/// Upload session messages to cloud storage via signed URL (best-effort).
/// Serialises the messages to JSON and uploads them under `share/{session_id}_{timestamp}_data.json`.
/// On failure the error is logged as a warning; the caller is expected to fall back to the backend API.
async fn upload_share_data_to_gcs(
    session_id: &str,
    messages: &[ExportedMessage],
    gcs_config: &crate::session::repo_changes::TraceExportConfig,
    auth_manager: Option<std::sync::Arc<xai_grok_login::AuthManager>>,
) {
    let data_json = match serde_json::to_vec(messages) {
        Ok(json) => json,
        Err(e) => {
            tracing::warn!(
                session_id = %session_id,
                error = %e,
                "Failed to serialise share data"
            );
            return;
        }
    };

    let timestamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let gcs_path = format!("share/{}_{}_data.json", session_id, timestamp);

    use crate::upload::gcs::WithAuth as _;
    if let Err(e) = xai_file_utils::gcs::upload_bytes_signed(
        &gcs_config.with_auth(auth_manager),
        &gcs_path,
        &data_json,
        "application/json",
    )
    .await
    {
        tracing::warn!(
            session_id = %session_id,
            error = %e,
            "Failed to upload share data via signed URL, \
             falling back to backend API"
        );
    }
}

/// Test-only no-network seam: while engaged, the share path skips the remote-settings gate and the trace context,
/// so it never reaches remote-settings, the signed-URL upload or the trace-metadata upload; only the backend client
/// (pointed at a loopback mock by the test) is called.
pub(crate) mod no_network {
    #[cfg(test)]
    static ENGAGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    pub(crate) fn engaged() -> bool {
        #[cfg(test)]
        return ENGAGED.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        false
    }

    #[cfg(test)]
    pub(crate) struct Guard(());

    #[cfg(test)]
    pub(crate) fn engage() -> Guard {
        ENGAGED.store(true, std::sync::atomic::Ordering::SeqCst);
        Guard(())
    }

    #[cfg(test)]
    impl Drop for Guard {
        fn drop(&mut self) {
            ENGAGED.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

fn require_xai_auth_for_share(
    auth_manager: &xai_grok_login::AuthManager,
) -> Result<xai_grok_login::GrokAuth, acp::Error> {
    super::auth_gate::require_xai_auth(
        auth_manager,
        "Authentication required to share session",
        "Share session is disabled. Run `grok login` to authenticate.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use std::sync::Arc;
    use tempfile::tempdir;
    use xai_grok_login::GrokComConfig;
    use xai_grok_login::{AuthMode, GrokAuth};

    fn make_auth_manager_with_token_expiring_in(
        ttl: Duration,
    ) -> (Arc<xai_grok_login::AuthManager>, tempfile::TempDir) {
        let dir = tempdir().expect("tempdir for share auth test");
        let mgr = Arc::new(xai_grok_login::AuthManager::new(
            dir.path(),
            GrokComConfig::default(),
        ));

        let expires_at = Utc::now() + ttl;

        // We must explicitly set oidc_issuer to a first-party xAI issuer.
        // Only OIDC tokens against https://auth.x.ai (or the local-dev equivalent) return true from is_xai_auth()
        // The share tests need that to exercise the happy path through require_xai_auth_for_share
        let auth = GrokAuth {
            auth_mode: AuthMode::Oidc,
            oidc_issuer: Some("https://auth.x.ai".to_string()),
            key: "test-key".into(),
            expires_at: Some(expires_at),
            create_time: Utc::now() - Duration::hours(1),
            ..Default::default()
        };
        mgr.hot_swap(auth);
        (mgr, dir)
    }

    #[test]
    fn share_works_outside_the_5m_early_invalidation_window() {
        let (mgr, _dir) = make_auth_manager_with_token_expiring_in(Duration::minutes(10));
        assert!(mgr.current().is_some());
        assert!(require_xai_auth_for_share(&mgr).is_ok());
    }

    #[test]
    fn share_succeeds_inside_the_5m_early_invalidation_window() {
        let (mgr, _dir) = make_auth_manager_with_token_expiring_in(Duration::seconds(1));
        // The regression state: the token sits inside the early-invalidation buffer
        assert!(
            mgr.current().is_none(),
            "current() drops the token inside the buffer"
        );
        assert!(mgr.expired_auth().is_some());

        // require_xai_auth_for_share reads current_or_expired(), so this passes
        let res = require_xai_auth_for_share(&mgr);
        assert!(
            res.is_ok(),
            "require_xai_auth_for_share must succeed for a still-valid buffered xAI token"
        );
    }

    #[test]
    fn share_fails_with_no_auth_at_all() {
        let dir = tempdir().expect("tempdir");
        let mgr = Arc::new(xai_grok_login::AuthManager::new(
            dir.path(),
            GrokComConfig::default(),
        ));
        assert!(require_xai_auth_for_share(&mgr).is_err());
    }

    #[test]
    fn share_rejects_non_xai_auth_with_actionable_grok_login_message() {
        let dir = tempdir().expect("tempdir");
        let mgr = Arc::new(xai_grok_login::AuthManager::new(
            dir.path(),
            GrokComConfig::default(),
        ));

        // API key is the simplest non-xAI credential (External and enterprise OIDC are also rejected the same way)
        let non_xai = GrokAuth {
            auth_mode: AuthMode::ApiKey,
            key: "xai-test-key".into(),
            create_time: Utc::now(),
            ..Default::default()
        };
        mgr.hot_swap(non_xai);

        let err = require_xai_auth_for_share(&mgr)
            .expect_err("non-xAI accounts (API key, External, enterprise IdP) must be rejected");

        // Test the *exact* actionable data string for the non-xAI path (distinct from the generic "Authentication required to share session" path)
        let serialized =
            serde_json::to_value(&err).expect("acp::Error serializes to JSON-RPC shape");
        let data = serialized
            .get("data")
            .and_then(|v| v.as_str())
            .expect("auth_required error carries a data string");

        assert_eq!(
            data,
            "Share session is disabled. Run `grok login` to authenticate."
        );
    }
}
