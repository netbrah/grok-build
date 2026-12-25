//! A server-rejected image is suppressed on retries and later requests.
//! The accepted history retains the original image.

mod acp_harness;

use acp_harness::{
    AutoApproveClient, RPC_TIMEOUT, connect_and_auth_live, loopback_config, prompt_turn,
    run_agent_test,
};
use agent_client_protocol::{self as acp, Agent as _};
use base64::Engine as _;
use serde_json::json;
use xai_grok_shell::sampling::{ContentPart, ConversationItem};
use xai_grok_shell::session::info::Info;
use xai_grok_shell::session::storage::{JsonlStorageAdapter, StorageAdapter};
use xai_grok_test_support::ScriptedResponse;

const SESSION_ID: &str = "poisoned-image-session";

/// Valid PNG above the dimension floor, so only the server's 400 rejects it.
fn poisoned_image_data_uri() -> String {
    let img: image::ImageBuffer<image::Rgb<u8>, Vec<u8>> =
        image::ImageBuffer::from_fn(32, 32, |x, y| image::Rgb([x as u8, y as u8, 0]));
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encode fixture png");
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png)
    )
}

/// Seed the journal with the image the mock will reject.
async fn seed_poisoned_session(cwd: &std::path::Path, image_url: &str) -> Info {
    let info = Info {
        id: acp::SessionId::new(SESSION_ID),
        cwd: cwd.to_string_lossy().into_owned(),
    };
    // Same adapter `session/load` uses.
    let storage = JsonlStorageAdapter::new();
    storage
        .init_session(&info, acp::ModelId::new("test-model"))
        .await
        .expect("init session");
    let mut user = match ConversationItem::user("what is in this image?") {
        ConversationItem::User(u) => u,
        _ => unreachable!(),
    };
    user.content.push(ContentPart::Image {
        url: std::sync::Arc::<str>::from(image_url),
    });
    storage
        .append_chat_message(&info, &ConversationItem::User(user))
        .await
        .expect("append user message");
    storage
        .append_chat_message(&info, &ConversationItem::assistant("A test pattern."))
        .await
        .expect("append assistant message");
    storage
        .close_writer(&info)
        .await
        .expect("close seed writer");
    info
}

/// Sampling bodies from the main turn, excluding turn-summary requests.
/// The agent may call either chat completions or the responses API.
fn sampling_bodies(server: &xai_grok_test_support::MockInferenceServer) -> Vec<String> {
    server
        .requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions" || r.path == "/v1/responses")
        .filter(|r| {
            !r.header("x-grok-req-id")
                .is_some_and(|id| id.starts_with("xai-turn-summary-"))
        })
        .map(|r| r.body.map(|b| b.to_string()).unwrap_or_default())
        .collect()
}

#[test]
fn poisoned_image_session_recovers_within_the_failing_turn() {
    run_agent_test(|cwd, server| async move {
        let image_url = poisoned_image_data_uri();
        let image_marker = &image_url[image_url.len() - 48..];
        let info = seed_poisoned_session(&cwd, &image_url).await;

        let (conn, _init) =
            connect_and_auth_live(AutoApproveClient, "test-client", loopback_config(&server)).await;
        tokio::time::timeout(
            RPC_TIMEOUT,
            conn.load_session(acp::LoadSessionRequest::new(
                info.id.clone(),
                cwd.to_path_buf(),
            )),
        )
        .await
        .expect("session/load timed out")
        .expect("session/load failed");

        // The 400 fires once on the foreground turn; auxiliary calls must not
        // consume it. The strip-retry falls through to the mock's default echo.
        let invalid_image = ScriptedResponse::json(
            400,
            json!({
                "code": "invalid_image",
                "error": "Base64 string of provided image cannot be decoded.",
            }),
        );
        let _reject_chat = server.expect_response(
            "invalid-image-chat",
            xai_grok_test_support::InferenceRequestMatcher::foreground(
                xai_grok_test_support::InferenceEndpoint::ChatCompletions,
            ),
            invalid_image.clone(),
        );
        let _reject_responses = server.expect_response(
            "invalid-image-responses",
            xai_grok_test_support::InferenceRequestMatcher::foreground(
                xai_grok_test_support::InferenceEndpoint::Responses,
            ),
            invalid_image,
        );

        prompt_turn(&conn, &info.id, "hi").await;

        let bodies = sampling_bodies(&server);
        let rejected = bodies
            .iter()
            .position(|body| body.contains(image_marker))
            .expect("a sampling attempt must carry the poisoned image");
        assert!(
            rejected + 1 < bodies.len(),
            "strip-retry must follow the rejected attempt, saw {} request(s)",
            bodies.len()
        );
        let retry = &bodies[rejected + 1];
        assert!(
            !retry.contains(image_marker),
            "strip-retry must not resend the poisoned image"
        );
        assert!(
            retry.contains("[image removed"),
            "strip-retry must carry the placeholder so the model knows an image was there"
        );

        // Persist: next turn must not resend or strip-retry.
        let turn_one_requests = sampling_bodies(&server).len();
        prompt_turn(&conn, &info.id, "hi again").await;
        let bodies = sampling_bodies(&server);
        assert_eq!(
            bodies.len(),
            turn_one_requests + 1,
            "second turn must succeed on its first attempt (no retry cycle)"
        );
        let second_turn = &bodies[bodies.len() - 1];
        assert!(
            !second_turn.contains(image_marker),
            "second turn must not resend the stripped image"
        );

        tokio::time::timeout(
            RPC_TIMEOUT,
            conn.close_session(acp::CloseSessionRequest::new(info.id.clone())),
        )
        .await
        .expect("session/close timed out")
        .expect("session/close failed");
        let dir = xai_grok_shell::session::persistence::session_dir(&info);
        let view = xai_grok_shell::session::SessionTranscriptReader::open(&dir)
            .expect("read accepted transcript");
        assert!(view.active_segment().is_some());
        let history = view.chat_history().expect("decode journal history");
        let original = history.iter().find_map(|item| match item {
            ConversationItem::User(user) if user.content.iter().any(
                |part| matches!(part, ContentPart::Image { url } if url.as_ref() == image_url.as_str()),
            ) => Some(user),
            _ => None,
        }).expect("the original image must survive request-local suppression");
        assert!(!original.content.iter().any(
            |part| matches!(part, ContentPart::Text { text } if text.contains("[image removed")),
        ));
        assert!(!dir.join("chat_history.jsonl").exists());
    });
}
