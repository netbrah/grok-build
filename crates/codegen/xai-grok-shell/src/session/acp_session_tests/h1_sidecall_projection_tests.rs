//! A legacy marker changes neither source history nor per-target wire projection.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::Bytes;
use axum::response::IntoResponse;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use futures_util::stream;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use xai_chat_state::{ChatPersistence, StrictAppendAck, StrictAppendError};
use xai_grok_sampling_types::{ApiBackend, ConversationItem, ConversationRequest};

use super::super::side_call::tests::{set_side_build_capture, take_captured_side_builds};
use super::super::support::{
    create_test_actor_with_chat_persistence, entry_with_search_flag, manager_with_entries,
};
use super::super::{SessionActor, compaction};
use super::{C1, GPT, has_ciphertext, next_send, seed, signed_reasoning, stored};

const CLAUDE_CIPHER: &str = "h1-side-claude-encrypted-content";

#[derive(Clone, Copy)]
enum Reply {
    /// 400 `invalid_encrypted_content` when the body carries Claude ciphertext, else a side-call answer.
    Side,
    /// Same 400, else a long local-compaction summary.
    Local,
    /// Same 400, else one Codex compaction item.
    Remote,
    /// The first remote call fails, another remote would succeed, and cold also fails.
    FirstThenRemote,
    /// Non-model-bound 400. Strip-once does not run.
    Plain400,
    /// 200 of `ok`, even when the body still carries ciphertext (pin fixtures).
    OkSide,
    OkLocal,
    OkRemote,
}

struct FileHistory {
    path: PathBuf,
}

impl FileHistory {
    fn write(&self, items: &[ConversationItem]) {
        let bytes = serde_json::to_vec(items).expect("history serializes");
        std::fs::write(&self.path, bytes).expect("history file writes");
    }
}

impl ChatPersistence for FileHistory {
    fn persist_message(&mut self, _item: &ConversationItem) {}

    fn persist_working_directory_switch_and_ack(
        &mut self,
        _item: &ConversationItem,
    ) -> oneshot::Receiver<Result<StrictAppendAck, StrictAppendError>> {
        let (reply, receiver) = oneshot::channel();
        let _ = reply.send(Ok(StrictAppendAck::Appended));
        receiver
    }

    fn replace_history(&mut self, items: &[ConversationItem]) {
        self.write(items);
    }

    fn flush(&mut self) {}
}

fn gpt_entry(strict: bool, codex: bool) -> crate::agent::config::ModelEntry {
    let mut entry = entry_with_search_flag(GPT, false);
    entry.info.strict_responses_input = strict;
    entry.info.api_backend = ApiBackend::Responses;
    if codex {
        entry.info.model_family = Some("codex".into());
        entry
            .info
            .wire_capabilities
            .get_or_insert_with(Default::default)
            .supports_remote_compaction = true;
    }
    entry
}

fn claude_turns(extra_gpt_reasoning: bool) -> Vec<ConversationItem> {
    let mut items = vec![
        ConversationItem::system("You are a helpful assistant."),
        ConversationItem::user("question"),
        signed_reasoning("rs_h1_owned", CLAUDE_CIPHER),
        ConversationItem::assistant_with_model("answer", C1),
    ];
    if extra_gpt_reasoning {
        // Target-owned, and deliberately without ciphertext. A gpt slug is AzStrict, so a
        // lenient row (ids kept) panics the debug outbound lint when `id` and
        // `encrypted_content` are both present. The item is still Reasoning the projection
        // keeps and strip-once removes; a per-attempt re-projection from raw brings it back.
        items.push(ConversationItem::Reasoning(
            xai_grok_sampling_types::rs::ReasoningItem {
                id: Some("rs_gpt_kept".to_owned()),
                summary: vec![xai_grok_sampling_types::rs::SummaryPart::SummaryText(
                    xai_grok_sampling_types::rs::SummaryTextContent {
                        text: "kept summary".to_owned(),
                    },
                )],
                content: None,
                encrypted_content: None,
                status: None,
            }
            .into(),
        ));
        items.push(ConversationItem::assistant_with_model("kept", GPT));
    }
    items
}

fn long_summary() -> String {
    format!("<summary>{}</summary>", "s".repeat(600))
}

fn enc_400() -> axum::response::Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        json!({
            "error": {
                "message": "The encrypted content for item rs_h1_owned could not be verified. Reason: Encrypted content could not be decrypted or parsed.",
                "type": "invalid_request_error",
                "code": "invalid_encrypted_content"
            }
        })
        .to_string(),
    )
        .into_response()
}

fn plain_400() -> axum::response::Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        json!({
            "error": {
                "message": "invalid request",
                "type": "invalid_request_error",
                "code": "invalid_request_error"
            }
        })
        .to_string(),
    )
        .into_response()
}

fn sse(events: Vec<Event>) -> axum::response::Response {
    let stream = stream::iter(events.into_iter().map(Ok::<_, std::convert::Infallible>));
    Sse::new(stream).into_response()
}

fn responses_text_events(delta: &str) -> Vec<Event> {
    let shell = |status: &str, output: serde_json::Value| {
        json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "model": "test-model",
            "status": status,
            "output": output
        })
    };
    // Include both the live deltas and the terminal output read by the collector.
    let message = json!([{
        "type": "message",
        "id": "msg_test",
        "status": "completed",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": delta, "annotations": [] }]
    }]);
    [
        json!({ "type": "response.created", "sequence_number": 0, "response": shell("in_progress", json!([])) }),
        json!({
            "type": "response.output_text.delta",
            "sequence_number": 1,
            "item_id": "msg_test",
            "output_index": 0,
            "content_index": 0,
            "delta": delta
        }),
        json!({ "type": "response.completed", "sequence_number": 2, "response": shell("completed", message) }),
    ]
    .into_iter()
    .map(|event| Event::default().data(event.to_string()))
    .collect()
}

fn side_events() -> Vec<Event> {
    responses_text_events("side answer")
}

fn local_events() -> Vec<Event> {
    responses_text_events(&long_summary())
}

fn remote_response() -> axum::response::Response {
    axum::Json(json!({
        "id": "resp_completed",
        "object": "response.compaction",
        "output": [
            {"type": "message", "role": "assistant", "status": "completed",
             "content": [{"type":"output_text", "text": long_summary()}]},
            {"type": "compaction", "encrypted_content": "opaque-compact"}
        ]
    }))
    .into_response()
}

struct Hit {
    body: String,
    ack: oneshot::Sender<()>,
}

struct Mock {
    reply: Reply,
    seen: AtomicU32,
    remote: AtomicU32,
    rejects: AtomicU32,
}

impl Mock {
    fn respond(&self, path: &str, body: &str) -> axum::response::Response {
        self.seen.fetch_add(1, Ordering::SeqCst);
        let remote = path == "/v1/responses/compact";
        if remote {
            self.remote.fetch_add(1, Ordering::SeqCst);
            let json: serde_json::Value = serde_json::from_str(body).unwrap();
            assert!(json.get("stream").is_none());
            assert!(json.get("store").is_none());
            assert!(json.get("input").is_some_and(serde_json::Value::is_array));
        }
        let cipher = body.contains(CLAUDE_CIPHER);
        let fail = match self.reply {
            Reply::Side | Reply::Local | Reply::Remote => cipher,
            Reply::FirstThenRemote => !remote || self.remote.load(Ordering::SeqCst) == 1,
            Reply::Plain400 => true,
            Reply::OkSide | Reply::OkLocal | Reply::OkRemote => false,
        };
        if fail {
            self.rejects.fetch_add(1, Ordering::SeqCst);
            return if matches!(self.reply, Reply::Plain400)
                || (!remote && matches!(self.reply, Reply::FirstThenRemote))
            {
                plain_400()
            } else {
                enc_400()
            };
        }
        let events = match self.reply {
            Reply::Side | Reply::OkSide => side_events(),
            Reply::Local | Reply::OkLocal => local_events(),
            Reply::Remote | Reply::FirstThenRemote | Reply::OkRemote if remote => {
                return remote_response();
            }
            Reply::Remote | Reply::FirstThenRemote | Reply::OkRemote => return plain_400(),
            Reply::Plain400 => unreachable!("plain 400 already returned"),
        };
        sse(events)
    }
}

async fn serve(reply: Reply) -> (String, mpsc::UnboundedReceiver<Hit>, Arc<Mock>) {
    let mock = Arc::new(Mock {
        reply,
        seen: AtomicU32::new(0),
        remote: AtomicU32::new(0),
        rejects: AtomicU32::new(0),
    });
    let (tx, rx) = mpsc::unbounded_channel::<Hit>();
    let app_mock = Arc::clone(&mock);
    let handler = post(move |uri: axum::http::Uri, body: Bytes| {
        let mock = Arc::clone(&app_mock);
        let tx = tx.clone();
        async move {
            let text = String::from_utf8_lossy(&body).into_owned();
            let (ack_tx, ack_rx) = oneshot::channel();
            let _ = tx.send(Hit {
                body: text.clone(),
                ack: ack_tx,
            });
            let _ = ack_rx.await;
            mock.respond(uri.path(), &text)
        }
    });
    let app = Router::new()
        .route("/v1/responses", handler.clone())
        .route("/v1/responses/compact", handler);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::task::spawn_local(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), rx, mock)
}

async fn boot(
    strict: bool,
    codex: bool,
    history_path: PathBuf,
) -> (Arc<SessionActor>, tempfile::TempDir) {
    let (manager, tmp) = manager_with_entries();
    manager.insert_test_entry(C1, entry_with_search_flag(C1, false));
    manager.insert_test_entry(GPT, gpt_entry(strict, codex));
    let (gateway_tx, _gateway_rx) =
        tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
    let (persistence_tx, _persistence_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::session::persistence::PersistenceMsg>();
    let (mut actor, _events) = create_test_actor_with_chat_persistence(
        0,
        256_000,
        85,
        gateway_tx,
        persistence_tx,
        Box::new(FileHistory { path: history_path }),
    )
    .await;
    actor.models_manager = manager;
    actor.compaction.compaction_mode = xai_chat_state::CompactionMode::Summary;
    actor.compaction.verbatim_input = true;
    {
        let mut slot = actor.agent.borrow_mut();
        let agent = &*slot;
        let mut policy = agent.compaction_policy().clone();
        policy.remote_compaction_v2 = codex;
        policy.memory_flush_enabled = false;
        *slot = xai_grok_agent::Agent::new(
            agent.definition().clone(),
            agent.prompt_context().clone(),
            agent.system_prompt().to_string(),
            agent.tool_bridge().clone(),
            agent.reminder_policy().clone(),
            policy,
            Vec::new(),
            true,
        );
    }
    // The loopback mock owns its API key. A session bearer may only be sent
    // to a trusted HTTPS endpoint, even after switching model families.
    actor.auth_method_id = super::super::support::test_auth_method_id("xai.api_key");
    let mut credentials = actor.chat_state_handle.get_credentials().await;
    credentials.auth_type = xai_chat_state::AuthType::ApiKey;
    credentials.route = None;
    actor.chat_state_handle.update_credentials(credentials);
    let mut cfg = actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .expect("test actor has a sampling config");
    cfg.model = C1.to_owned();
    cfg.supports_search_tool = false;
    actor.chat_state_handle.update_sampling_config(cfg);
    (Arc::new(actor), tmp)
}

fn row(base_url: &str, strict: bool, codex: bool) -> xai_grok_sampler::SamplerConfig {
    xai_grok_sampler::SamplerConfig {
        model: GPT.to_owned(),
        max_completion_tokens: codex.then_some(24_000),
        model_family: codex.then_some(xai_grok_sampling_types::ModelFamily::Codex),
        api_backend: ApiBackend::Responses,
        base_url: base_url.to_owned(),
        api_key: Some("test-key".into()),
        route: Some(
            gpt_entry(strict, codex)
                .info
                .bind(base_url, xai_grok_shell_base::provider::AuthMethod::ApiKey),
        ),
        ..Default::default()
    }
}

async fn install_target(actor: &Arc<SessionActor>, base_url: &str, strict: bool, codex: bool) {
    actor
        .handle_set_session_model(super::super::support::test_model_switch(row(
            base_url, strict, codex,
        )))
        .await
        .expect("idle switch");
}

fn disk_bytes(path: &std::path::Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_default()
}

fn items_json(items: &[ConversationItem]) -> String {
    serde_json::to_string(items).expect("items serialize")
}

fn request_has_cipher(request: &ConversationRequest) -> bool {
    serde_json::to_string(&request.items)
        .unwrap_or_default()
        .contains(CLAUDE_CIPHER)
}

fn request_has_id(request: &ConversationRequest, id: &str) -> bool {
    serde_json::to_string(&request.items)
        .unwrap_or_default()
        .contains(id)
}

fn assert_cold_prefixes(
    requests: &[ConversationRequest],
    source: &[ConversationItem],
    strict: bool,
) {
    use crate::session::helpers::session_compact::build_compaction_prompt;
    use crate::session::two_pass::{
        TWO_PASS_DEFAULT_SPLIT_FRACTION, split_conversation_for_two_pass,
    };
    let split = split_conversation_for_two_pass(source, TWO_PASS_DEFAULT_SPLIT_FRACTION);
    let mut systems: Vec<_> = source
        .iter()
        .take_while(|item| matches!(item, ConversationItem::System(_)))
        .cloned()
        .collect();
    let mut recent = systems.clone();
    recent.extend_from_slice(split.tail);
    systems.push(ConversationItem::user_meta(long_summary()));
    systems.push(ConversationItem::user_meta(long_summary()));
    let expected = [
        (split.prefix.to_vec(), "Summarize the older history."),
        (
            recent,
            "Record recent state, unresolved work and the latest user intent exactly.",
        ),
        (
            systems,
            "Merge the older history using the recent note to resolve conflicts. The recent note will be appended verbatim.",
        ),
    ];
    assert_eq!(requests.len(), expected.len());
    let prompt = build_compaction_prompt(None, false);
    for (request, (mut golden, instruction)) in requests.iter().zip(expected) {
        golden.push(ConversationItem::user(format!("{instruction}\n\n{prompt}")));
        assert_eq!(
            items_json(&request.items),
            items_json(&golden),
            "strict={strict} cold input changed before projection for {instruction}"
        );
    }
}

async fn snapshot_matches(
    actor: &SessionActor,
    pre: &[ConversationItem],
    path: &std::path::Path,
    pre_disk: &[u8],
) {
    assert_eq!(
        items_json(&stored(actor).await),
        items_json(pre),
        "in-memory conversation changed before the send returned"
    );
    assert_eq!(
        disk_bytes(path),
        pre_disk,
        "on-disk history changed before the send returned"
    );
}

/// Pause the mock on each request so the store can be read before install.
async fn drive<T>(
    op: impl std::future::Future<Output = T>,
    hits: &mut mpsc::UnboundedReceiver<Hit>,
    actor: &SessionActor,
    pre: &[ConversationItem],
    path: &std::path::Path,
    pre_disk: &[u8],
) -> T {
    let op = std::pin::pin!(op);
    let mut op = op;
    loop {
        tokio::select! {
            biased;
            hit = hits.recv() => {
                let hit = hit.expect("mock closed before the call finished");
                assert!(!hit.body.contains(CLAUDE_CIPHER));
                assert!(!hit.body.contains("rs_h1_owned"));
                snapshot_matches(actor, pre, path, pre_disk).await;
                let _ = hit.ack.send(());
            }
            result = &mut op => return result,
        }
    }
}

async fn fixture(
    strict: bool,
    codex: bool,
    armed: bool,
    reply: Reply,
    with_gpt_reasoning: bool,
) -> Fixture {
    let dir = tempfile::tempdir().expect("history dir");
    let path = dir.path().join("chat_history.json");
    let (base_url, hits, mock) = serve(reply).await;
    let (actor, manager_tmp) = boot(strict, codex, path.clone()).await;
    let history = claude_turns(with_gpt_reasoning);
    seed(&actor, history.clone()).await;
    install_target(&actor, &base_url, strict, codex).await;
    super::set_pending_switch_projection_dir_for_test(Some(dir.path().to_owned()));
    let marker = dir.path().join(super::PENDING_SWITCH_PROJECTION_FILE);
    if armed {
        std::fs::write(&marker, b"1").unwrap();
    }
    assert_eq!(
        items_json(&stored(&actor).await),
        items_json(&history),
        "the switch must leave the stored conversation raw"
    );
    let pre_disk = disk_bytes(&path);
    assert!(
        !pre_disk.is_empty(),
        "seed must have written the on-disk history"
    );
    assert!(has_ciphertext(&stored(&actor).await, CLAUDE_CIPHER));
    Fixture {
        actor,
        hits,
        mock,
        history,
        path,
        pre_disk,
        marker,
        _guard: super::MarkerDirGuard,
        _dir: dir,
        _manager_tmp: manager_tmp,
    }
}

struct Fixture {
    actor: Arc<SessionActor>,
    hits: mpsc::UnboundedReceiver<Hit>,
    mock: Arc<Mock>,
    history: Vec<ConversationItem>,
    path: PathBuf,
    pre_disk: Vec<u8>,
    marker: PathBuf,
    _guard: super::MarkerDirGuard,
    _dir: tempfile::TempDir,
    _manager_tmp: tempfile::TempDir,
}

fn assert_projected_side(request: &ConversationRequest, strict: bool) {
    // The send-only projector runs in the sampler after this capture.
    // The mock inspects the final bytes before sending its reply.
    assert!(
        request_has_cipher(request),
        "strict={strict} source copy lost opaque data"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn btw_projects_request_locally_when_armed() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, false, true, Reply::Side, false).await;
                set_side_build_capture(true);
                let actor = Arc::clone(&fx.actor);
                let result = drive(
                    async move { actor.handle_side_question("why", Vec::new()).await },
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let builds = take_captured_side_builds();
                set_side_build_capture(false);
                assert!(
                    fx.mock.rejects.load(Ordering::SeqCst) == 0,
                    "strict={strict} /btw saw invalid_encrypted_content rejects={}",
                    fx.mock.rejects.load(Ordering::SeqCst)
                );
                let request = builds.first().expect("btw built a request");
                assert_projected_side(request, strict);
                assert!(result.is_ok(), "strict={strict} /btw: {result:?}");
                assert_eq!(
                    items_json(&stored(&fx.actor).await),
                    items_json(&fx.history)
                );
                assert_eq!(disk_bytes(&fx.path), fx.pre_disk);
                assert!(fx.marker.exists());
            })
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn title_refresh_projects_request_locally_when_armed() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, false, true, Reply::Side, false).await;
                set_side_build_capture(true);
                let actor = Arc::clone(&fx.actor);
                let title = drive(
                    async move { actor.generate_refreshed_title().await },
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let builds = take_captured_side_builds();
                set_side_build_capture(false);
                assert!(
                    fx.mock.rejects.load(Ordering::SeqCst) == 0,
                    "strict={strict} title refresh saw invalid_encrypted_content rejects={}",
                    fx.mock.rejects.load(Ordering::SeqCst)
                );
                let request = builds.first().expect("title refresh built a request");
                assert_projected_side(request, strict);
                assert!(
                    title.is_some(),
                    "strict={strict} title refresh returned nothing"
                );
                assert_eq!(
                    items_json(&stored(&fx.actor).await),
                    items_json(&fx.history)
                );
                assert_eq!(disk_bytes(&fx.path), fx.pre_disk);
                assert!(fx.marker.exists());
            })
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn side_call_bytes_unchanged_when_not_armed() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, false, false, Reply::OkSide, false).await;
                set_side_build_capture(true);
                let actor = Arc::clone(&fx.actor);
                let joined = drive(
                    tokio::task::spawn_local(async move {
                        actor.handle_side_question("why", Vec::new()).await
                    }),
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let builds = take_captured_side_builds();
                set_side_build_capture(false);
                joined.expect("unarmed /btw").expect("send succeeded");
                assert!(fx.mock.seen.load(Ordering::SeqCst) > 0);
                let request = builds.first().expect("unarmed btw built a request");
                assert!(
                    request.items.len() > fx.history.len(),
                    "the side call appends its instruction"
                );
                assert_eq!(
                    items_json(&request.items[..fx.history.len()]),
                    items_json(&fx.history),
                    "strict={strict} unarmed /btw changed the history prefix"
                );
                assert!(request_has_cipher(request));
                assert!(request_has_id(request, "rs_h1_owned"));
                assert!(!fx.marker.exists());
            })
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn local_compaction_request_unchanged_when_not_armed() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, false, false, Reply::OkLocal, false).await;
                crate::session::helpers::session_compact::reset_local_compact_requests_for_test();
                let actor = Arc::clone(&fx.actor);
                let joined = drive(
                    tokio::task::spawn_local(async move { actor.run_compact().await }),
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let sent =
                    crate::session::helpers::session_compact::take_local_compact_requests_for_test(
                    );
                joined
                    .expect("unarmed local compact")
                    .expect("send succeeded");
                assert_eq!(fx.mock.seen.load(Ordering::SeqCst), 3);
                assert_cold_prefixes(&sent, &fx.history, strict);
                let request = sent.first().expect("local compact sent a request");
                assert!(request_has_cipher(request));
                assert!(request_has_id(request, "rs_h1_owned"));
            })
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn remote_v2_compaction_request_unchanged_when_not_armed() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, true, false, Reply::OkRemote, false).await;
                compaction::reset_remote_v2_attempts_for_test();
                let actor = Arc::clone(&fx.actor);
                let joined = drive(
                    tokio::task::spawn_local(async move { actor.run_compact().await }),
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let sent = compaction::take_remote_v2_attempts_for_test();
                joined.expect("unarmed v2 compact").expect("send succeeded");
                assert_eq!(fx.mock.seen.load(Ordering::SeqCst), 1);
                assert_eq!(fx.mock.remote.load(Ordering::SeqCst), 1);
                let request = sent.first().expect("v2 compact sent a request");
                let golden: Vec<_> = fx
                    .history
                    .iter()
                    .skip_while(|item| matches!(item, ConversationItem::System(_)))
                    .cloned()
                    .collect();
                assert_eq!(
                    items_json(&request.items),
                    items_json(&golden),
                    "strict={strict} unarmed v2 request is not the pre-hook golden"
                );
                assert!(request_has_cipher(request));
                assert!(request_has_id(request, "rs_h1_owned"));
            })
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn local_compaction_request_projected_when_armed() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, false, true, Reply::Local, false).await;
                crate::session::helpers::session_compact::reset_local_compact_requests_for_test();
                let actor = Arc::clone(&fx.actor);
                let result = drive(
                    async move { actor.run_compact().await },
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let sent =
                    crate::session::helpers::session_compact::take_local_compact_requests_for_test();
                assert_cold_prefixes(&sent, &fx.history, strict);
                assert!(
                    fx.mock.rejects.load(Ordering::SeqCst) == 0,
                    "strict={strict} local compact saw invalid_encrypted_content rejects={}",
                    fx.mock.rejects.load(Ordering::SeqCst)
                );
                let request = sent.first().expect("local compact sent a request");
                assert!(
                    request_has_cipher(request),
                    "strict={strict} local compact request must retain the source before wire projection"
                );
                assert!(result.is_ok(), "strict={strict} local compact: {result:?}");
                let installed = stored(&fx.actor).await;
                assert!(
                    !has_ciphertext(&installed, CLAUDE_CIPHER),
                    "installed history still holds the foreign ciphertext"
                );
                assert!(
                    installed
                        .iter()
                        .all(|item| !matches!(item, ConversationItem::Reasoning(_))),
                    "installed history still holds Reasoning"
                );
                assert!(fx.marker.exists());
                let _ = next_send(&fx.actor).await;
                assert!(!fx.marker.exists());
            })
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn remote_v2_compaction_request_projected_when_armed() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, true, true, Reply::Remote, false).await;
                compaction::reset_remote_v2_attempts_for_test();
                let actor = Arc::clone(&fx.actor);
                let result = drive(
                    async move { actor.run_compact().await },
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let sent = compaction::take_remote_v2_attempts_for_test();
                assert_eq!(fx.mock.seen.load(Ordering::SeqCst), 1);
                assert_eq!(fx.mock.remote.load(Ordering::SeqCst), 1);
                assert!(
                    fx.mock.rejects.load(Ordering::SeqCst) == 0,
                    "strict={strict} v2 compact saw invalid_encrypted_content rejects={}",
                    fx.mock.rejects.load(Ordering::SeqCst)
                );
                let request = sent.first().expect("v2 compact sent a request");
                assert!(
                    request_has_cipher(request),
                    "strict={strict} v2 request must retain the source before wire projection"
                );
                assert!(result.is_ok(), "strict={strict} v2 compact: {result:?}");
                let installed = stored(&fx.actor).await;
                let systems = fx
                    .history
                    .iter()
                    .take_while(|item| matches!(item, ConversationItem::System(_)))
                    .count();
                // System prefix, plus the server history: the genuine user tail and one
                // compaction item (`build_codex_remote_compaction_v2_history`). No interjections.
                assert_eq!(
                    installed.len(),
                    systems + 2,
                    "strict={strict} installed v2 history: {}",
                    items_json(&installed)
                );
                assert!(matches!(installed[0], ConversationItem::System(_)));
                assert!(
                    installed
                        .iter()
                        .any(|item| item.text_content().contains("question")),
                    "strict={strict} installed v2 history dropped the user tail"
                );
                assert!(
                    items_json(&installed).contains("opaque-compact"),
                    "strict={strict} installed v2 history is missing the server compaction item"
                );
                let canonical = installed
                    .iter()
                    .find(|item| {
                        xai_grok_sampling_types::HistoryProjector::compaction_native(item).is_some()
                    })
                    .expect("a native checkpoint with a canonical fallback");
                assert!(canonical.text_content().contains(&"s".repeat(600)));
                // #17 nit 1: the installed user tail is the raw store's user items, byte
                // for byte. Only the request is projected; store-bound bytes stay raw.
                let users = |items: &[ConversationItem]| {
                    items_json(
                        &items
                            .iter()
                            .filter(|item| matches!(item, ConversationItem::User(_)))
                            .cloned()
                            .collect::<Vec<_>>(),
                    )
                };
                assert_eq!(
                    users(&installed),
                    users(&fx.history),
                    "strict={strict} installed v2 user tail differs from the raw store's user items"
                );
                assert!(
                    installed
                        .iter()
                        .all(|item| !matches!(item, ConversationItem::Reasoning(_)))
                );
                assert!(fx.marker.exists());
                let _ = next_send(&fx.actor).await;
                assert!(!fx.marker.exists());
            })
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn remote_v2_ambiguous_rejection_cannot_strip_or_retry() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, true, true, Reply::FirstThenRemote, true).await;
                compaction::reset_remote_v2_attempts_for_test();
                let actor = Arc::clone(&fx.actor);
                let result = drive(
                    async move { actor.run_compact().await },
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let sent = compaction::take_remote_v2_attempts_for_test();
                assert!(
                    result.is_err(),
                    "strict={strict} ambiguous rejection must fail closed"
                );
                assert_eq!(sent.len(), 1);
                assert_eq!(fx.mock.remote.load(Ordering::SeqCst), 1);
                assert_eq!(
                    fx.mock.seen.load(Ordering::SeqCst),
                    2,
                    "one remote then one failing cold pass"
                );
                assert_eq!(
                    items_json(&stored(&fx.actor).await),
                    items_json(&fx.history)
                );
                assert_eq!(disk_bytes(&fx.path), fx.pre_disk);
            })
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn compaction_failure_leaves_store_raw_and_marker_armed() {
    for strict in [true, false] {
        for codex in [false, true] {
            tokio::task::LocalSet::new()
                .run_until(async move {
                    let mut fx = fixture(strict, codex, true, Reply::Plain400, false).await;
                    let actor = Arc::clone(&fx.actor);
                    let result = drive(
                        async move { actor.run_compact().await },
                        &mut fx.hits,
                        &fx.actor,
                        &fx.history,
                        &fx.path,
                        &fx.pre_disk,
                    )
                    .await;
                    assert!(
                        result.is_err(),
                        "strict={strict} codex={codex} compact should fail"
                    );
                    assert_eq!(
                        items_json(&stored(&fx.actor).await),
                        items_json(&fx.history)
                    );
                    assert_eq!(disk_bytes(&fx.path), fx.pre_disk);
                    assert!(fx.marker.exists());
                    assert!(has_ciphertext(&stored(&fx.actor).await, CLAUDE_CIPHER));
                    let request = next_send(&fx.actor).await;
                    assert!(has_ciphertext(&request.items, CLAUDE_CIPHER));
                    assert!(has_ciphertext(&stored(&fx.actor).await, CLAUDE_CIPHER));
                    assert!(!fx.marker.exists());
                })
                .await;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn side_call_after_marker_consumption_still_projects_for_target() {
    for strict in [true, false] {
        tokio::task::LocalSet::new()
            .run_until(async move {
                let mut fx = fixture(strict, false, true, Reply::Side, false).await;
                assert!(fx.marker.exists());
                let _ = next_send(&fx.actor).await;
                assert!(!fx.marker.exists());
                assert_eq!(
                    items_json(&stored(&fx.actor).await),
                    items_json(&fx.history)
                );
                set_side_build_capture(true);
                let actor = Arc::clone(&fx.actor);
                let result = drive(
                    async move { actor.handle_side_question("why", Vec::new()).await },
                    &mut fx.hits,
                    &fx.actor,
                    &fx.history,
                    &fx.path,
                    &fx.pre_disk,
                )
                .await;
                let builds = take_captured_side_builds();
                set_side_build_capture(false);
                assert!(
                    fx.mock.rejects.load(Ordering::SeqCst) == 0,
                    "strict={strict} /btw after marker consumption saw invalid_encrypted_content"
                );
                let request = builds.first().expect("btw built a request");
                assert_projected_side(request, strict);
                assert!(result.is_ok(), "strict={strict} s8 /btw: {result:?}");
                assert!(!fx.marker.exists());
                assert_eq!(
                    items_json(&stored(&fx.actor).await),
                    items_json(&fx.history)
                );
            })
            .await;
    }
}
