//! `x.ai/feedback/upload-trace` extension handler: gate, archive, and one-shot upload of the session trace.
use super::{ExtResult, parse_params};
use crate::agent::MvpAgent;
use crate::session::FeedbackTraceUploadIntent;
use agent_client_protocol as acp;
/// Bounds the one-shot GCS upload so a stalled connection can't hang the ACP handler; sized for the 50 MiB archive cap on a slow uplink.
const FEEDBACK_TRACE_UPLOAD_TIMEOUT_SECS: u64 = 120;
pub(super) async fn handle_upload_trace(agent: &MvpAgent, args: &acp::ExtRequest) -> ExtResult {
    use crate::upload::gcs::WithAuth as _;
    let auth_manager = Some(agent.auth_manager.clone());
    handle_upload_trace_with(agent, args, move |config, path, archive| async move {
        xai_file_utils::gcs::upload_bytes(
            &config.with_auth(auth_manager),
            &path,
            &archive,
            "application/gzip",
        )
        .await
    })
    .await
}

pub(crate) async fn handle_upload_trace_with<F, Fut>(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
    upload: F,
) -> ExtResult
where
    F: FnOnce(crate::session::repo_changes::TraceExportConfig, String, Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<String>>,
{
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct UploadTraceRequest {
        session_id: String,
        /// Absent on legacy trace-card uploads; an unknown value fails the parse.
        #[serde(default)]
        intent: Option<FeedbackTraceUploadIntent>,
        /// Shell-issued by the successful feedback POST and consumed before archive I/O.
        #[serde(default)]
        trace_upload_token: Option<String>,
    }
    let req: UploadTraceRequest = parse_params(args)?;
    if !agent.cfg.borrow().is_feedback_enabled()
        || agent
            .auth_manager
            .current_or_expired()
            .is_some_and(|a| a.is_zdr_team())
        || agent.team_blocks_one_shot_trace_upload()
    {
        return Err(acp::Error::internal_error().data("trace upload is not available"));
    }
    let sid: acp::SessionId = req.session_id.clone().into();
    let Some(handle) = agent.resident_handle(&sid) else {
        return Err(
            acp::Error::invalid_params().data(format!("session not found: {}", req.session_id))
        );
    };
    let is_allowed = match req.intent {
        Some(FeedbackTraceUploadIntent::SendThisSession) => req
            .trace_upload_token
            .as_deref()
            .is_some_and(|token| agent.consume_feedback_trace_upload_grant(token, &sid)),
        None => req.trace_upload_token.is_none() && agent.cfg.borrow().is_trace_upload_enabled(),
    };
    if !is_allowed {
        return Err(acp::Error::internal_error().data("trace upload is not available"));
    }
    let snapshot = handle.sync_and_pin().await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            return acp::Error::invalid_params().data("session directory not found");
        }
        acp::Error::internal_error().data(format!("couldn't build session archive: {error}"))
    })?;
    let session_id = req.session_id.clone();
    let archive = tokio::task::spawn_blocking(move || {
        let summary = snapshot.summary()?;
        if summary.info.id != sid {
            return Err(xai_grok_feedback::ArchiveError::Pack(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "feedback session identity mismatch",
            )));
        }
        xai_grok_feedback::build_session_archive(snapshot.trace_files(), &session_id)
    })
    .await
    .map_err(|e| acp::Error::internal_error().data(format!("couldn't build session archive: {e}")))?
    .map_err(|e| {
        acp::Error::internal_error().data(format!("couldn't build session archive: {e}"))
    })?;
    let Some(gcs_config) = agent
        .one_shot_feedback_gcs_config(req.session_id.clone())
        .await
    else {
        return Err(acp::Error::internal_error().data("trace upload is not available"));
    };
    let object_path = format!("{}/feedback_trace.tar.gz", req.session_id);
    match tokio::time::timeout(
        std::time::Duration::from_secs(FEEDBACK_TRACE_UPLOAD_TIMEOUT_SECS),
        upload(gcs_config, object_path.clone(), archive),
    )
    .await
    {
        Ok(Ok(_)) => super::to_ext_response(Ok(serde_json::json!({
            "uploaded": true,
            "objectPath": object_path,
        }))),
        Ok(Err(e)) => Err(acp::Error::internal_error().data(format!("trace upload failed: {e:#}"))),
        Err(_) => Err(acp::Error::internal_error().data("trace upload timed out")),
    }
}
