//! Offline session lifecycle through the public ACP connection.
#![cfg(all(unix, feature = "test-support"))]
mod acp_harness;
use acp_harness::{
    RPC_TIMEOUT, RecordingClient, connect_and_auth_live, ext_method, loopback_config, new_session,
    prompt_turn, run_agent_test,
};
use agent_client_protocol::{self as acp, Agent as _};
use serde_json::json;
use tokio::time::timeout;
use xai_grok_shell::session::{SessionTranscriptReader, info::Info, persistence::session_dir};

async fn close(conn: acp::ClientSideConnection, id: &acp::SessionId) {
    timeout(
        RPC_TIMEOUT,
        conn.close_session(acp::CloseSessionRequest::new(id.clone())),
    )
    .await
    .unwrap()
    .unwrap();
}

#[test]
fn acp_harness_compaction_cancel_resume_ordered_updates() {
    run_agent_test(|cwd, server| async move {
        let connect =
            |client| connect_and_auth_live(client, "compaction-test", loopback_config(&server));
        let (conn, _) = connect(RecordingClient::default()).await;
        let id = new_session(&conn, &cwd).await;
        let dir = session_dir(&Info {
            id: id.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
        });
        server.set_response("first answer");
        prompt_turn(&conn, &id, "first question").await;

        let note =
            "Restore the index, keep the staged files and verify the final diff.\n".repeat(12);
        server.set_response(&note);
        ext_method(&conn, "x.ai/compact_conversation", json!({"sessionId":id})).await;
        let accepted = SessionTranscriptReader::open(&dir).unwrap();
        let compacted = accepted.chat_history().unwrap();
        assert!(
            compacted
                .iter()
                .any(|row| row.text_content().contains(note.trim()))
        );
        assert_eq!(
            accepted
                .files()
                .filter(|(name, _)| name.starts_with("compaction_checkpoints/"))
                .count(),
            1
        );

        server.set_foreground_hold();
        let request = acp::PromptRequest::new(id.clone(), vec!["cancel this turn".into()]);
        let cancel = async {
            server.wait_until_parked_replies(1).await;
            conn.cancel(acp::CancelNotification::new(id.clone()))
                .await
                .unwrap();
        };
        let (result, ()) = timeout(RPC_TIMEOUT, async {
            tokio::join!(conn.prompt(request), cancel)
        })
        .await
        .unwrap();
        server.release_parked_replies();
        assert_eq!(result.unwrap().stop_reason, acp::StopReason::Cancelled);
        close(conn, &id).await;

        server.set_response("answer on resume");
        let (conn, _) = connect(RecordingClient::default()).await;
        timeout(
            RPC_TIMEOUT,
            conn.resume_session(acp::ResumeSessionRequest::new(id.clone(), cwd.clone())),
        )
        .await
        .unwrap()
        .unwrap();
        prompt_turn(&conn, &id, "after resume").await;
        close(conn, &id).await;

        let reopened = SessionTranscriptReader::open(&dir).unwrap();
        assert_eq!(
            reopened
                .files()
                .filter(|(name, _)| name.starts_with("compaction_checkpoints/"))
                .count(),
            1
        );
        assert!(
            reopened
                .chat_history()
                .unwrap()
                .iter()
                .any(|row| row.text_content().contains(note.trim()))
        );
        let replay = RecordingClient::default();
        let (conn, _) = connect(replay.clone()).await;
        timeout(
            RPC_TIMEOUT,
            conn.load_session(acp::LoadSessionRequest::new(id.clone(), cwd)),
        )
        .await
        .unwrap()
        .unwrap();
        close(conn, &id).await;
        let messages = replay
            .recorded_updates()
            .into_iter()
            .filter_map(|update| {
                matches!(
                    update["sessionUpdate"].as_str()?,
                    "user_message_chunk" | "agent_message_chunk"
                )
                .then(|| update["content"]["text"].as_str().map(str::to_owned))
                .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            [
                "first question",
                "first answer",
                "cancel this turn",
                "after resume",
                "answer on resume"
            ]
        );
    });
}
