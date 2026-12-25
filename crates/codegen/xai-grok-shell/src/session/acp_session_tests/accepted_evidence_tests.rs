// Accepted 5.5 pins for 4e613345, 213b324a, 1ac98545, and f6ffc034.
// Included from `native_history_policy_tests.rs`.

use xai_grok_sampling_types::conversation::native_search_history::{
    NativeHistoryRequirement, NativeResponseStatus, NativeUnavailable,
};
use xai_grok_sampling_types::conversation::projection::{
    Boundary, NativeReplayDialect, NativeReplayDomain, TargetRoute,
};

fn fixture_payload(name: &str) -> &'static str {
    match name {
        "opus" => include_str!(
            "../../../../xai-grok-sampler/tests/fixtures/messages-order/claude-opus-5.5.json"
        ),
        "sonnet" => include_str!(
            "../../../../xai-grok-sampler/tests/fixtures/messages-order/claude-sonnet-5.5.json"
        ),
        "ant-opus" => include_str!(
            "../../../../xai-grok-sampler/tests/fixtures/messages-order/ant-keep-opus-5.5.content.json"
        ),
        "ant-sonnet" => include_str!(
            "../../../../xai-grok-sampler/tests/fixtures/messages-order/ant-keep-sonnet-5.5.content.json"
        ),
        other => panic!("unknown accepted-evidence fixture {other}"),
    }
}

fn load_55(name: &str) -> (Vec<Value>, Vec<Value>) {
    let fixture: Value = serde_json::from_str(fixture_payload(name)).unwrap();
    let frames = fixture["frames"].as_array().unwrap().clone();
    let content = fixture["content"].as_array().unwrap().clone();
    (frames, content)
}

fn fidelity_frames(mut frames: Vec<Value>) -> Vec<Value> {
    let delta = frames
        .iter_mut()
        .find(|frame| frame["delta"]["type"] == "thinking_delta")
        .expect("5.5 fixture has a thinking_delta");
    delta["delta"]["not_a_typed_field"] = json!("fidelity-twin");
    frames
}

fn message_terminal(reason: &str) -> Value {
    json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_details":null},
        "usage":{"input_tokens":11,"output_tokens":7,"cache_read_input_tokens":4,
            "cache_creation_input_tokens":5,"output_tokens_details":{"thinking_tokens":2}}})
}

fn ra_frames(name: &str) -> (Vec<Value>, String, Vec<String>) {
    let (frames, content) = load_55(name);
    let server_indexes: Vec<u64> = frames
        .iter()
        .filter(|frame| {
            frame["type"] == "content_block_start"
                && frame["content_block"]["type"] == "server_tool_use"
        })
        .map(|frame| frame["index"].as_u64().unwrap())
        .collect();
    assert!(
        server_indexes.len() >= 2,
        "R-a truncates after the second server_tool_use"
    );
    let second = server_indexes[1];
    let cut = frames
        .iter()
        .position(|frame| frame["type"] == "content_block_stop" && frame["index"] == second)
        .expect("second server_tool_use closes");
    let mut kept = frames[..=cut].to_vec();
    // A text block keeps the turn from being reasoning-only. The discovery group
    // stays unpaired, so the stop reason still selects AbandonedPending or LivePending.
    let text_index = second + 1;
    kept.push(json!({"type":"content_block_start","index":text_index,"content_block":{"type":"text","text":""}}));
    kept.push(json!({"type":"content_block_delta","index":text_index,"delta":{"type":"text_delta","text":"done"}}));
    kept.push(json!({"type":"content_block_stop","index":text_index}));
    kept.push(message_terminal("end_turn"));
    kept.push(json!({"type":"message_stop"}));
    let abandoned_id = frames
        .iter()
        .find(|frame| {
            frame["type"] == "content_block_start" && frame["index"] == second
        })
        .unwrap()["content_block"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let turn_ids: Vec<String> = content
        .iter()
        .filter_map(|block| {
            block
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| block.get("tool_use_id").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .collect();
    (kept, abandoned_id, turn_ids)
}

fn plain_end_turn() -> Vec<Value> {
    vec![
        json!({"type":"message_start","message":{
            "id":"msg_accepted_next","type":"message","role":"assistant","model":"test",
            "content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0,
                "cache_read_input_tokens":4,"cache_creation_input_tokens":0,
                "cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0}}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"noted"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{
            "input_tokens":11,"output_tokens":2,"cache_read_input_tokens":4}}),
        json!({"type":"message_stop"}),
    ]
}

fn replay_domain(server: &MockInferenceServer) -> NativeReplayDomain {
    NativeReplayDomain {
        backend: xai_grok_sampling_types::ApiBackend::Messages,
        dialect: NativeReplayDialect::Messages,
        model: "test".into(),
        row: "test".into(),
        provider: "offline".into(),
        deployment: "loopback".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", server.url().trim_end_matches('/')),
        principal: "nonsecret-fixture".into(),
    }
}

async fn sample_script(frames: Vec<Value>) -> (NativeHistorySession, MockInferenceServer) {
    let server = MockInferenceServer::start().await.unwrap();
    server.set_capture_request_bytes(true);
    server.enqueue_response("/v1/messages", native_history_script(frames));
    let session = NativeHistorySession::new(&server).await;
    session.sample().await;
    (session, server)
}

fn messages_raw_bodies(server: &MockInferenceServer) -> Vec<String> {
    server
        .requests()
        .into_iter()
        .filter(|entry| entry.path.contains("/v1/messages"))
        .map(|entry| entry.raw_body.unwrap_or_default())
        .collect()
}

fn source_bytes(session: &NativeHistorySession) -> Value {
    let current: Value = serde_json::from_slice(
        &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
    )
    .unwrap();
    native_blob(session.directory.path(), &current["source"])
}

async fn overflow_compact(
    session: &NativeHistorySession,
) -> Result<SamplerFailureRecovery, acp::Error> {
    let mut history = session.actor.chat_state_handle.get_conversation().await;
    if !matches!(history.first(), Some(ConversationItem::System(_))) {
        history.insert(
            0,
            ConversationItem::system("Preserve the captured native source."),
        );
        session
            .actor
            .chat_state_handle
            .replace_conversation(history);
    }
    session
        .actor
        .chat_state_handle
        .record_token_usage(80_000);
    let mut binding = session
        .actor
        .chat_state_handle
        .capture_transport_binding()
        .await
        .expect("transport binding");
    tokio::time::timeout(
        NATIVE_TIMEOUT,
        session.actor.handle_sampling_failure(
            k3q_overflow_error(),
            &mut binding,
            0,
            transient_state(0, false),
            false,
            TurnParkState::Fresh,
        ),
    )
    .await
    .expect("compaction decision")
}

fn refusal_code(error: &acp::Error) -> Option<&str> {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
}

async fn c1_leg(fidelity: bool) -> (bool, bool, bool) {
    let (frames, _) = load_55("opus");
    let frames = if fidelity {
        fidelity_frames(frames)
    } else {
        frames
    };
    let (session, server) = sample_script(frames).await;
    let before = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .expect("native read")
        .checkpoint
        .expect("5.5 capture retained a checkpoint");
    let status = before
        .source
        .responses
        .last()
        .map(|response| response.status)
        .expect("5.5 capture stored a response");
    if fidelity {
        assert_eq!(
            status,
            NativeResponseStatus::PartialTerminal(NativeUnavailable::Fidelity)
        );
    } else {
        assert_eq!(status, NativeResponseStatus::Accepted);
    }
    let unretained = session
        .actor
        .chat_state_handle
        .native_source_unretained()
        .await;
    let generation = before.record.generation;
    let source = source_bytes(&session);
    let authority = session
        .directory
        .path()
        .join("native_history/authority.json");
    let authority_before = std::fs::read(&authority).expect("authority before compaction");
    let mut history = session.actor.chat_state_handle.get_conversation().await;
    history.insert(
        0,
        ConversationItem::system("Preserve the captured native source."),
    );
    session
        .actor
        .chat_state_handle
        .replace_conversation(history);
    server.set_response(
        "<summary>Retain the captured native server call and its backed source.</summary>"
            .repeat(24),
    );
    // `run_compact` (`/compact`) does not consult `native_source_unretained`.
    // The refusal the brief cites is `run_compact_only` (`compaction.rs:3215`),
    // which context-overflow reaches through `handle_sampling_failure`. c1 uses
    // that path so "gate always true" turns this leg red. c3 covers the
    // auto-compact trigger into the same function.
    let cleaned = overflow_compact(&session).await;
    let ok = matches!(cleaned, Ok(SamplerFailureRecovery::CompactAndResubmit));
    assert!(ok, "retained Accepted 5.5 compaction is Ok");
    let authority_after = std::fs::read(&authority).expect("authority remains");
    // Compaction replaces the conversation, so a checkpoint read that also
    // calls matches_history reports StaleHistory. Generation lives in the
    // authority high_water, which the loader requires to equal record.generation.
    let authority_value: Value = serde_json::from_slice(&authority_after).unwrap();
    let generation_after = authority_value["high_water"]
        .as_u64()
        .expect("authority high_water is the checkpoint generation");
    let source_after = source_bytes(&session);
    assert_eq!(
        authority_after, authority_before,
        "compaction does not publish a new native generation"
    );
    assert_eq!(generation_after, generation, "compaction leaves generation unchanged");
    assert_eq!(source_after, source, "compaction leaves source bytes unchanged");
    (!unretained, ok, generation_after == generation)
}

#[tokio::test(flavor = "current_thread")]
async fn c1_accepted_5_5_retained_allows_compaction() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let accepted = c1_leg(false).await;
            let fidelity = c1_leg(true).await;
            assert_eq!(
                accepted, (true, true, true),
                "admitted Accepted 5.5 is retained and compaction is Ok: {accepted:?}"
            );
            assert_eq!(
                fidelity, accepted,
                "Fidelity has the same compaction outcome; the gate does not depend on status"
            );
        })
        .await;
}

fn parked_attempt(admitted: bool, raw: Value) -> xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    NativeAttemptEvidence {
        attempt: 1,
        admitted,
        response_started: true,
        provider_response_id: Some(json!("msg_c2")),
        source_stop_reason: Some("end_turn".into()),
        stream_complete: true,
        status: NativeResponseStatus::Accepted,
        blocks: vec![NativeCapturedBlock {
            wire_index: 0,
            arrival_ordinal: 0,
            raw: raw.to_string(),
            partial_json: None,
            state: NativeBlockState::ClosedFaithful,
        }],
        usage: std::collections::BTreeMap::new(),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1),
        http_dispatches: 1,
        observed_bytes: 80,
        failed_block: None,
        view_roles: Vec::new(),
        view_digests: Vec::new(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn c2_unadmitted_pending_blocks_compaction() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (frames, content) = load_55("opus");
            let (session, server) = sample_script(frames).await;
            let retained = session
                .actor
                .chat_state_handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            let lineage = retained.record.lineage.id.clone();
            let request_id = xai_grok_sampler::RequestId::random();
            let lease = session
                .actor
                .chat_state_handle
                .begin_native_capture(lineage, request_id.as_str().into(), 2)
                .await
                .unwrap();
            let raw = content
                .into_iter()
                .find(|block| block["type"] == "server_tool_use")
                .unwrap();
            let ack = session
                .actor
                .chat_state_handle
                .append_native_evidence(
                    request_id.as_str().into(),
                    lease,
                    xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(
                        std::sync::Arc::new(parked_attempt(false, raw)),
                    ),
                )
                .await
                .unwrap();
            assert!(
                matches!(ack, xai_chat_state::persistence::native::NativeAppendAck::Unchanged),
                "unadmitted 5.5 evidence stays pending between Attempt and Released"
            );
            assert!(session.actor.chat_state_handle.native_source_unretained().await);
            server.set_response(
                "<summary>Retain the captured native server call and its backed source.</summary>"
                    .repeat(24),
            );
            let refused = overflow_compact(&session).await;
            assert_eq!(
                refused.as_ref().err().and_then(refusal_code),
                Some("native_history_pre_loss_compaction"),
                "unadmitted pending evidence refuses compaction"
            );
        })
        .await;
}

/// add30 B (HANDOFF-apex-harness.md:2339-2490 @478cfc1, øp Q3 "compaction
/// check: only when the new path is on"): a session whose capture holds
/// unadmitted pending evidence, ready for a manual `run_compact` (slash
/// `/compact` and the ext `compact` request).
async fn add30b_pending_unadmitted_session() -> (NativeHistorySession, MockInferenceServer) {
    let (frames, content) = load_55("opus");
    let (session, server) = sample_script(frames).await;
    let retained = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let lineage = retained.record.lineage.id.clone();
    let request_id = xai_grok_sampler::RequestId::random();
    let lease = session
        .actor
        .chat_state_handle
        .begin_native_capture(lineage, request_id.as_str().into(), 2)
        .await
        .unwrap();
    let raw = content
        .into_iter()
        .find(|block| block["type"] == "server_tool_use")
        .unwrap();
    let ack = session
        .actor
        .chat_state_handle
        .append_native_evidence(
            request_id.as_str().into(),
            lease,
            xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(
                std::sync::Arc::new(parked_attempt(false, raw)),
            ),
        )
        .await
        .unwrap();
    assert!(matches!(ack, xai_chat_state::persistence::native::NativeAppendAck::Unchanged));
    let mut history = session.actor.chat_state_handle.get_conversation().await;
    if !matches!(history.first(), Some(ConversationItem::System(_))) {
        history.insert(0, ConversationItem::system("Preserve the captured native source."));
        session.actor.chat_state_handle.replace_conversation(history);
    }
    assert!(session.actor.chat_state_handle.native_source_unretained().await);
    server.set_response(
        "<summary>Retain the captured native server call and its backed source.</summary>"
            .repeat(24),
    );
    (session, server)
}

/// add30 B, Selected: manual `run_compact` during unadmitted pending evidence
/// refuses with `native_history_pre_loss_compaction`, like `run_compact_only`.
#[tokio::test(flavor = "current_thread")]
async fn add30b_selected_manual_compact_refuses_unadmitted_pending() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (session, _server) = add30b_pending_unadmitted_session().await;
            let refused = super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                .scope(NativeHistoryRequirement::Selected, async {
                    tokio::time::timeout(NATIVE_TIMEOUT, session.actor.run_compact())
                        .await
                        .expect("manual compaction decision")
                })
                .await;
            assert_eq!(
                refused.as_ref().err().and_then(refusal_code),
                Some("native_history_pre_loss_compaction"),
                "Selected: unadmitted pending evidence refuses manual compaction: {refused:?}"
            );
        })
        .await;
}

/// add30 B, Inactive (production today): manual `run_compact` is unaffected
/// by unadmitted pending evidence.
#[tokio::test(flavor = "current_thread")]
async fn add30b_inactive_manual_compact_is_unaffected_by_unadmitted_pending() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (session, _server) = add30b_pending_unadmitted_session().await;
            let compacted = super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                .scope(NativeHistoryRequirement::Inactive, async {
                    tokio::time::timeout(NATIVE_TIMEOUT, session.actor.run_compact())
                        .await
                        .expect("manual compaction decision")
                })
                .await;
            assert!(
                compacted.is_ok(),
                "Inactive: manual compaction is not gated: {compacted:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn c2b_pending_then_admitted_applied_clears_pending_and_allows_compaction() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use xai_grok_sampling_types::conversation::native_search_history::*;
            let server = MockInferenceServer::start().await.unwrap();
            let session = NativeHistorySession::new(&server).await;
            session
                .actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("seed the lease"))
                .await;
            let lineage = session.actor.session_id_string();
            let request_id = xai_grok_sampler::RequestId::random();
            let lease = session
                .actor
                .chat_state_handle
                .begin_native_capture(lineage, request_id.as_str().into(), 2)
                .await
                .unwrap();
            let raw = json!({
                "type":"server_tool_use","id":"srvtoolu_c2b_pending","name":"tool_search_tool_regex",
                "input":{"query":"unretained"}
            });
            let mut pending = parked_attempt(false, raw.clone());
            pending.blocks.clear();
            session
                .actor
                .chat_state_handle
                .append_native_evidence(
                    request_id.as_str().into(),
                    lease.clone(),
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(pending)),
                )
                .await
                .unwrap();
            assert!(session.actor.chat_state_handle.native_source_unretained().await);
            let call = json!({
                "type":"server_tool_use","id":"srvtoolu_c2b","name":"tool_search_tool_regex",
                "input":{"query":"account"}
            });
            let result = json!({
                "type":"tool_search_tool_result","tool_use_id":"srvtoolu_c2b",
                "content":{"type":"tool_search_tool_search_result","tool_references":[]}
            });
            let call_output = ConversationItem::Discovery {
                item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(call.clone()).unwrap(),
            };
            let result_output = ConversationItem::Discovery {
                item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(result.clone()).unwrap(),
            };
            let admitted = NativeAttemptEvidence {
                attempt: 2,
                admitted: true,
                response_started: true,
                provider_response_id: Some(json!("msg_c2b")),
                source_stop_reason: Some("end_turn".into()),
                stream_complete: true,
                status: NativeResponseStatus::Accepted,
                blocks: vec![
                    NativeCapturedBlock {
                        wire_index: 0,
                        arrival_ordinal: 0,
                        raw: call.to_string(),
                        partial_json: None,
                        state: NativeBlockState::ClosedFaithful,
                    },
                    NativeCapturedBlock {
                        wire_index: 1,
                        arrival_ordinal: 1,
                        raw: result.to_string(),
                        partial_json: None,
                        state: NativeBlockState::ClosedFaithful,
                    },
                ],
                usage: std::collections::BTreeMap::from([("input_tokens".into(), json!(1))]),
                messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
                latency_ms: Some(1),
                http_dispatches: 1,
                observed_bytes: 80,
                failed_block: None,
                view_roles: vec![Some((0, "Discovery".into())), Some((1, "Discovery".into()))],
                view_digests: vec![
                    xai_chat_state::persistence::native::history_boundary(std::slice::from_ref(
                        &call_output,
                    ))
                    .unwrap()
                    .digest,
                    xai_chat_state::persistence::native::history_boundary(std::slice::from_ref(
                        &result_output,
                    ))
                    .unwrap()
                    .digest,
                ],
            };
            let ack = session
                .actor
                .chat_state_handle
                .append_native_evidence(
                    request_id.as_str().into(),
                    lease,
                    NativeEvidenceEvent::Attempt(std::sync::Arc::new(admitted)),
                )
                .await
                .expect("admitted append applies and clears pending");
            assert!(
                matches!(ack, xai_chat_state::persistence::native::NativeAppendAck::Applied { .. }),
                "admitted append is Applied, ack={ack:?}"
            );
            session.actor.chat_state_handle.push_model_output(call_output);
            session.actor.chat_state_handle.push_model_output(result_output);
            session.actor.chat_state_handle.get_conversation().await;
            assert!(
                !session.actor.chat_state_handle.native_source_unretained().await,
                "pending.clear() drops the unretained gate"
            );
            server.set_response(
                "<summary>Retain the captured native server call and its backed source.</summary>"
                    .repeat(24),
            );
            let cleaned = overflow_compact(&session).await;
            assert!(
                matches!(cleaned, Ok(SamplerFailureRecovery::CompactAndResubmit)),
                "compaction is Ok once pending is cleared"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn c3_auto_compact_after_accepted_not_refused() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (frames, _) = load_55("opus");
            let (session, server) = sample_script(frames).await;
            assert!(!session.actor.chat_state_handle.native_source_unretained().await);
            session.actor.chat_state_handle.record_token_usage(230_000);
            let mut history = session.actor.chat_state_handle.get_conversation().await;
            history.insert(
                0,
                ConversationItem::system("Preserve the captured native source."),
            );
            session
                .actor
                .chat_state_handle
                .replace_conversation(history);
            let trigger = session
                .actor
                .check_auto_compact_needed()
                .await
                .expect("an Accepted turn still trips the auto-compact trigger");
            server.set_response(
                "<summary>Retain the captured native server call and its backed source.</summary>"
                    .repeat(24),
            );
            let cleaned = tokio::time::timeout(
                NATIVE_TIMEOUT,
                session.actor.run_compact_only(trigger, false),
            )
            .await
            .expect("auto compact")
            ;
            assert!(
                cleaned
                    .as_ref()
                    .err()
                    .and_then(refusal_code)
                    != Some("native_history_pre_loss_compaction"),
                "auto-compact after Accepted is not the unretained refusal: {cleaned:?}"
            );
            assert!(cleaned.is_ok(), "auto-compact after Accepted runs: {cleaned:?}");
        })
        .await;
}

struct RaDrive {
    state: String,
    actions: Vec<String>,
    omit_lost: Vec<bool>,
    commit: String,
    bodies: Vec<String>,
    count: usize,
    abandoned_id: String,
    /// `build_messages_request` messages for the conversation at the next send.
    f_messages: String,
    /// Serialized conversation after the next user item, including any repair.
    history: String,
    /// Checkpoint group states after the next user item (the cancel point).
    cancel_state: String,
    /// Terminal marker outcomes after the next user item.
    cancel_terminal: Vec<String>,
    /// Waiting-client deliveries after the next user item.
    cancel_waiting: Vec<String>,
}

async fn drive_ra(stop: &str, post: bool) -> RaDrive {
    let (mut frames, abandoned_id, _) = ra_frames("opus");
    if stop != "end_turn" {
        let terminal = frames
            .iter_mut()
            .find(|frame| frame["type"] == "message_delta")
            .unwrap();
        terminal["delta"]["stop_reason"] = json!(stop);
    }
    drive_frames(frames, abandoned_id, post).await
}

/// How the turn that is later cancelled was sampled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelledTurn {
    /// The passive fixture sampler: `run_turn_via_sampler` (Legacy publication,
    /// no primary record). No production call site samples this way.
    Legacy,
    /// The production primary path (`turn.rs:3364` is the only production
    /// sampler call) under Inactive: Deferred capture, then
    /// `record_response_items` and a `Committed` resolve (`turn.rs:3941-3946`).
    PrimaryInactive,
    /// The same primary path with a Selected bound build, owner, and
    /// `finalize_native_history_primary` (`turn.rs:3186-3205`, `:3334-3337`).
    PrimarySelected,
}

/// How the dangling client tool_use is answered before the next send.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelRoute {
    /// The next user prompt repairs it (`DanglingToolCallReason::UserCancelled`).
    UserPrompt,
    /// A harness halt repairs it first (`DanglingToolCallReason::HarnessHalted`).
    HarnessHalted,
}

async fn flush_native_session(session: &NativeHistorySession) {
    let (respond_to, ack) = tokio::sync::oneshot::channel();
    session
        .persistence
        .tx
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    tokio::time::timeout(NATIVE_TIMEOUT, ack)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

async fn sample_primary(session: &NativeHistorySession, domain: &NativeReplayDomain, selected: bool) {
    let actor = session.actor.clone();
    actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("find the account"))
        .await;
    let requirement = if selected {
        NativeHistoryRequirement::Selected
    } else {
        NativeHistoryRequirement::Inactive
    };
    super::switch_projection::HISTORY_S3_TEST_DOMAIN
        .scope(domain.clone(), async {
            super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                .scope(requirement, async {
                    actor
                        .session_turn_active
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    let owner = if selected {
                        Some(
                            actor
                                .chat_state_handle
                                .register_native_history_owner(
                                    actor.session_id_string(),
                                    "cancelled-primary".into(),
                                    domain.clone(),
                                    xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner::OwningPrimary,
                                    actor.session_turn_active.clone(),
                                )
                                .await
                                .expect("primary owner"),
                        )
                    } else {
                        None
                    };
                    let entry = match &owner {
                        Some(owner) => xai_chat_state::NativeHistoryEntry::captured(
                            NativeHistoryRequirement::Selected,
                            xai_chat_state::NativeHistoryEntryIntent::OwningPrimary(owner.token()),
                        ),
                        None => xai_chat_state::NativeHistoryEntry::send_only(
                            NativeHistoryRequirement::Inactive,
                        ),
                    };
                    let candidates = xai_chat_state::NativeToolCandidates::builtins_only(Vec::new())
                        .with_history_entry(entry)
                        .unwrap();
                    let (mut request, mut binding) = actor
                        .chat_state_handle
                        .build_request_with_binding(
                            candidates,
                            None,
                            false,
                            None,
                            actor.session_id_string(),
                            "cancelled-primary".into(),
                        )
                        .await
                        .expect("primary bound build");
                    request.x_grok_turn_idx = Some(actor.current_turn_number.get().to_string());
                    if selected {
                        (request, _) = actor
                            .finalize_native_history_primary(request, &mut binding)
                            .await
                            .unwrap_or_else(|error| panic!("finalize: {}", error.message));
                    }
                    let mut budget = actor.rate_limit_wait_budget(None);
                    let (outcome, receipt) = actor
                        .run_primary_turn_via_sampler(
                            request,
                            binding,
                            &mut budget,
                            sampler_turn::TransientRetryState {
                                step_attempts: 0,
                                prompt_attempts: 0,
                                episode_start: None,
                                enabled: false,
                            },
                            false,
                            TurnParkState::Fresh,
                        )
                        .await
                        .unwrap_or_else(|error| panic!("primary turn: {}", error.message));
                    let SamplerTurnOutcome::Response(response, metrics) = outcome else {
                        panic!("expected the accepted Messages response");
                    };
                    assert!(receipt.is_some(), "the primary turn holds a Deferred receipt");
                    actor.record_response_token_usage(&response, Some(metrics.time_to_last_byte_ms));
                    actor
                        .record_response_items(response.items, response.usage.is_some())
                        .await;
                    actor
                        .resolve_primary_native(
                            receipt,
                            xai_chat_state::persistence::native::NativePrimaryDecision::Committed,
                        )
                        .await;
                    drop(owner);
                    actor
                        .session_turn_active
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                })
                .await
        })
        .await;
    actor.chat_state_handle.get_conversation().await;
    flush_native_session(session).await;
}

async fn drive_frames(frames: Vec<Value>, abandoned_id: String, post: bool) -> RaDrive {
    drive_cancel(frames, abandoned_id, post, CancelledTurn::Legacy, CancelRoute::UserPrompt).await
}

async fn drive_cancel(
    frames: Vec<Value>,
    abandoned_id: String,
    post: bool,
    cancelled: CancelledTurn,
    route: CancelRoute,
) -> RaDrive {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let server = MockInferenceServer::start().await.unwrap();
    server.set_capture_request_bytes(true);
    server.enqueue_response("/v1/messages", native_history_script(frames));
    server.enqueue_response("/v1/messages", native_history_script(plain_end_turn()));
    let session = NativeHistorySession::new(&server).await;
    match cancelled {
        CancelledTurn::Legacy => session.sample().await,
        CancelledTurn::PrimaryInactive => sample_primary(&session, &replay_domain(&server), false).await,
        CancelledTurn::PrimarySelected => sample_primary(&session, &replay_domain(&server), true).await,
    }
    let checkpoint = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .expect("R-a read")
        .checkpoint
        .expect("R-a checkpoint");
    let state = checkpoint
        .ledger
        .groups
        .iter()
        .map(|group| group.state.clone())
        .collect::<Vec<_>>()
        .join(",");
    let prompt = "next selected prompt";
    if route == CancelRoute::HarnessHalted {
        session
            .actor
            .chat_state_handle
            .repair_dangling_after_harness_halt("kp_port_b_test", Default::default());
    }
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user(prompt))
        .await;
    let history_items = session.actor.chat_state_handle.get_conversation().await;
    let history = serde_json::to_string(&history_items).unwrap();
    let cancelled = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .expect("cancel read")
        .checkpoint
        .expect("cancel checkpoint");
    let cancel_state = cancelled
        .ledger
        .groups
        .iter()
        .map(|group| group.state.clone())
        .collect::<Vec<_>>()
        .join(",");
    let cancel_terminal = cancelled
        .ledger
        .lifecycle
        .terminal
        .values()
        .map(|marker| format!("{:?}", marker.outcome))
        .collect::<Vec<_>>();
    let cancel_waiting = cancelled
        .ledger
        .lifecycle
        .waiting_clients
        .iter()
        .map(|waiting| waiting.delivery.clone())
        .collect::<Vec<_>>();
    let mut config = session
        .actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .unwrap();
    config.supports_search_tool = true;
    session.actor.chat_state_handle.update_sampling_config(config);
    let domain = replay_domain(&server);
    let actor = session.actor.clone();
    let drive = {
        super::switch_projection::HISTORY_S3_TEST_DOMAIN
        .scope(domain.clone(), async {
            super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                .scope(NativeHistoryRequirement::Selected, async {
                    assert_eq!(
                        super::switch_projection::select_native_history(
                            xai_grok_sampling_types::ApiBackend::Responses,
                            false,
                            false,
                        ),
                        NativeHistoryRequirement::Selected
                    );
                    actor
                        .session_turn_active
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    let owner = actor
                        .chat_state_handle
                        .register_native_history_owner(
                            actor.session_id_string(),
                            "accepted-ra-next".into(),
                            domain.clone(),
                            NativeProjectionOwner::OwningPrimary,
                            actor.session_turn_active.clone(),
                        )
                        .await
                        .expect("owner");
                    let candidates = xai_chat_state::NativeToolCandidates::builtins_only(Vec::new())
                        .with_history_entry(xai_chat_state::NativeHistoryEntry::captured(
                            super::switch_projection::select_native_history(
                            xai_grok_sampling_types::ApiBackend::Responses,
                            false,
                            false,
                        ),
                            xai_chat_state::NativeHistoryEntryIntent::OwningPrimary(owner.token()),
                        ))
                        .unwrap();
                    let (request, _) = actor
                        .chat_state_handle
                        .build_request_with_binding(
                            candidates,
                            None,
                            false,
                            None,
                            actor.session_id_string(),
                            "accepted-ra-next".into(),
                        )
                        .await
                        .expect("bound_build");
                    let preparation = request
                        .native_bound_preparation
                        .clone()
                        .expect("Selected bound_build returns a preparation");
                    let admission = request.search_admission.unwrap_or(xai_grok_sampling_types::SearchAdmission {
                        supports_search_tool: true,
                        has_searchable_tools: true,
                    });
                    let route = TargetRoute::new(
                        xai_grok_sampling_types::ApiBackend::Messages,
                        Boundary::Vertex,
                        admission,
                    );
                    let committed = actor
                        .chat_state_handle
                        .commit_native_history_projection(preparation, request, route)
                        .await;
                    let commit = format!("{committed:?}");
                    let actions = committed
                        .as_ref()
                        .ok()
                        .map(|completion| {
                            completion
                                .core
                                .decision
                                .groups
                                .iter()
                                .map(|group| format!("{:?}", group.action))
                                .collect()
                        })
                        .unwrap_or_default();
                    let omit_lost = committed
                        .as_ref()
                        .ok()
                        .map(|completion| {
                            completion
                                .core
                                .accounting
                                .raw_members
                                .iter()
                                .filter(|member| {
                                    member.action
                                        == xai_grok_sampling_types::conversation::projection::NativeHistoryAction::OmitSendOnly
                                })
                                .map(|member| member.lost)
                                .collect()
                        })
                        .unwrap_or_default();
                    let f_messages = committed
                        .as_ref()
                        .ok()
                        .map(|completion| {
                            let projected = xai_grok_sampling_types::ConversationRequest {
                                items: completion.send_after.clone(),
                                model: Some("test".into()),
                                search_admission: Some(admission),
                                max_output_tokens: Some(4096),
                                ..Default::default()
                            };
                            let body = serde_json::to_value(
                                xai_grok_sampling_types::build_messages_request(&projected),
                            )
                            .unwrap();
                            serde_json::to_string(&body["messages"]).unwrap()
                        })
                        .unwrap_or_default();
                    drop(owner);
                    actor
                        .session_turn_active
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    (commit, actions, omit_lost, f_messages)
                })
                .await
        })
        .await
    };
    let mut salvage = length_salvage::LengthSalvage::new(None);
    let mut sampling = Default::default();
    let actor = session.actor.clone();
    let sent = if !post {
        Ok(())
    } else {
        super::switch_projection::HISTORY_S3_TEST_DOMAIN
        .scope(domain, async {
            super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                .scope(NativeHistoryRequirement::Selected, async {
                    actor
                        .session_turn_active
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    let outcome = actor
                        .process_conversation_turn_with_recovery(
                            "accepted-ra-send",
                            None,
                            None,
                            None,
                            &mut salvage,
                            &mut sampling,
                        )
                        .await;
                    actor
                        .session_turn_active
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    outcome.map(|_| ())
                })
                .await
        })
        .await
    };
    if let Err(error) = &sent {
        panic!(
            "R-a next Selected send failed: {} data={}",
            error.message,
            error
                .data
                .as_ref()
                .map(|data| data.to_string())
                .unwrap_or_default()
        );
    }
    RaDrive {
        state,
        actions: drive.1,
        omit_lost: drive.2,
        commit: drive.0,
        f_messages: drive.3,
        bodies: messages_raw_bodies(&server),
        count: server.messages_request_count(),
        abandoned_id,
        history,
        cancel_state,
        cancel_terminal,
        cancel_waiting,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn o1_ra_end_turn_accepted_5_5_is_abandoned_pending() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let drive = drive_ra("end_turn", false).await;
            assert!(
                drive.state.split(',').any(|state| state == "AbandonedPending"),
                "R-a stores AbandonedPending, states={}",
                drive.state
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn o2_abandoned_pending_plan_is_omit_send_only() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // post=true reaches validate_decisions on the next Selected send.
            // The OmitSendOnly clause lives there; the commit alone does not.
            let drive = drive_ra("end_turn", true).await;
            assert!(
                drive.actions.iter().any(|action| action == "OmitSendOnly"),
                "bound_build on R-a is OmitSendOnly/Fresh, commit={} actions={:?}",
                drive.commit,
                drive.actions
            );
            assert!(
                !drive.commit.starts_with("Err"),
                "o2 bound_build result: {}",
                drive.commit
            );
        })
        .await;
}

fn o2c_incomplete_tool_use_frames() -> Vec<Value> {
    let (mut frames, _, _) = ra_frames("opus");
    let delta_at = frames
        .iter()
        .position(|frame| frame["type"] == "message_delta")
        .expect("R-a frames end on message_delta");
    let tool_index = frames
        .iter()
        .filter(|frame| frame["type"] == "content_block_start")
        .map(|frame| frame["index"].as_u64().unwrap())
        .max()
        .unwrap()
        + 1;
    frames[delta_at]["delta"]["stop_reason"] = json!("tool_use");
    let block = vec![
        json!({"type":"content_block_start","index":tool_index,"content_block":{
            "type":"tool_use","id":"toolu_o2c","name":"fleet__monitor_alert_lookup","input":{}
        }}),
        json!({"type":"content_block_delta","index":tool_index,"delta":{
            "type":"input_json_delta","partial_json":"{}"
        }}),
        json!({"type":"content_block_stop","index":tool_index}),
    ];
    frames.splice(delta_at..delta_at, block);
    frames
}

#[tokio::test(flavor = "current_thread")]
async fn o2c_selected_plain_cancel_of_accepted_tool_use_turn_records_current_behaviour() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // (i) Complete discovery groups. The next user item is the cancel:
            // `push_user_message` repairs a dangling client tool_use with
            // `DanglingToolCallReason::UserCancelled` (`mutations.rs:939-940`),
            // so the tail is `[ToolResult, User]` and replay stays on F.
            let (frames, _) = load_55("opus");
            let drive = drive_frames(frames, String::new(), false).await;
            assert!(
                !drive.state.is_empty()
                    && drive.state.split(',').all(|state| state == "Completed"),
                "complete 5.5 discovery groups stay Completed, states={}",
                drive.state
            );
            assert!(
                drive.history.contains("Tool execution was cancelled by the user"),
                "the next user item repairs the dangling client tool_use: {}",
                drive.history
            );
            assert!(
                drive.actions.iter().any(|action| action == "F"),
                "unadmitted completed groups replay as F, actions={:?} commit={}",
                drive.actions,
                drive.commit
            );
            assert!(
                !drive.commit.starts_with("Err"),
                "a completed-group cancel does not take the abandoned Incomplete branch: {}",
                drive.commit
            );

            // (ii) Incomplete discovery plus a client tool_use, sampled on the
            // production primary path under Selected. The cancel flips the group
            // to AbandonedPending with a Cancelled marker, and the next Selected
            // send is Ok with OmitSendOnly (kp-port-b.md:45; was Err(Incomplete)).
            let drive = drive_cancel(
                o2c_incomplete_tool_use_frames(),
                "toolu_o2c".into(),
                false,
                CancelledTurn::PrimarySelected,
                CancelRoute::UserPrompt,
            )
            .await;
            assert_kp_port_b_clean(&drive);
        })
        .await;
}

/// kp-port-b Selected-mode cancel gap (`kp-port-b.md:43-45`): a plain user
/// cancel of an Accepted stop-`tool_use` turn whose search group is incomplete
/// must flip `LivePending` to `AbandonedPending` with a `Cancelled` marker, as
/// the `Rejected` arm of `resolve_primary` does, and must never re-arm; the
/// next Selected send is then `Ok` with `OmitSendOnly`.
#[tokio::test(flavor = "current_thread")]
async fn kp_port_b_plain_cancel_of_incomplete_accepted_tool_use_abandons_group_and_next_send_is_clean() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let drive = drive_cancel(
                o2c_incomplete_tool_use_frames(),
                "toolu_o2c".into(),
                false,
                CancelledTurn::PrimarySelected,
                CancelRoute::UserPrompt,
            )
            .await;
            assert_kp_port_b_clean(&drive);
        })
        .await;
}

/// c8: the same wedge through `repair_dangling_after_harness_halt`
/// (`DanglingToolCallReason::HarnessHalted`, add30 A(b)).
#[tokio::test(flavor = "current_thread")]
async fn kp_port_b_harness_halt_of_incomplete_accepted_tool_use_abandons_group_and_next_send_is_clean() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let drive = drive_cancel(
                o2c_incomplete_tool_use_frames(),
                "toolu_o2c".into(),
                false,
                CancelledTurn::PrimarySelected,
                CancelRoute::HarnessHalted,
            )
            .await;
            assert!(
                drive.history.contains("Tool execution was halted by the harness"),
                "the harness halt answers the client tool_use: {}",
                drive.history
            );
            assert_kp_port_b_clean(&drive);
        })
        .await;
}

/// R1 (øp Q1, 2026-12-01 14:16 ET: "flip NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE
/// to true"): a cancel of a turn bound under Inactive writes the cancel
/// transition, so a later Selected send is not wedged on LivePending.
#[tokio::test(flavor = "current_thread")]
async fn kp_port_b_r1_inactive_cancel_then_selected_send_is_not_wedged() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let drive = drive_cancel(
                o2c_incomplete_tool_use_frames(),
                "toolu_o2c".into(),
                false,
                CancelledTurn::PrimaryInactive,
                CancelRoute::UserPrompt,
            )
            .await;
            assert_kp_port_b_clean(&drive);
        })
        .await;
}

fn assert_kp_port_b_clean(drive: &RaDrive) {
    assert!(
        drive.state.split(',').any(|state| state == "LivePending"),
        "precondition: the Accepted stop tool_use turn stores LivePending, states={}",
        drive.state
    );
    assert!(
        drive.history.contains("Tool execution was cancelled by the user")
            || drive.history.contains("Tool execution was halted by the harness"),
        "precondition: the cancel repairs the dangling client tool_use: {}",
        drive.history
    );
    assert!(
        !drive.cancel_state.is_empty()
            && drive.cancel_state.split(',').all(|state| state != "LivePending")
            && drive.cancel_state.split(',').any(|state| state == "AbandonedPending"),
        "the cancel flips LivePending to AbandonedPending and never re-arms, states={}",
        drive.cancel_state
    );
    assert!(
        drive.cancel_terminal.iter().any(|outcome| outcome == "Cancelled"),
        "the cancel writes a Cancelled terminal marker, markers={:?}",
        drive.cancel_terminal
    );
    assert!(
        drive.cancel_waiting.iter().all(|delivery| delivery != "Waiting"),
        "no waiting client stays Waiting after the cancel: {:?}",
        drive.cancel_waiting
    );
    assert!(
        !drive.commit.starts_with("Err"),
        "the next Selected send is Ok, commit={}",
        drive.commit
    );
    assert!(
        drive.actions.iter().any(|action| action == "OmitSendOnly"),
        "the abandoned group is OmitSendOnly on the next send, actions={:?}",
        drive.actions
    );
}

fn body_messages(raw: &str) -> Vec<Value> {
    let body: Value = serde_json::from_str(raw).unwrap();
    body["messages"].as_array().cloned().unwrap_or_default()
}

fn o_body<'a>(drive: &'a RaDrive) -> &'a str {
    drive
        .bodies
        .iter()
        .rev()
        .find(|body| !body.is_empty())
        .map(String::as_str)
        .unwrap_or("")
}

#[tokio::test(flavor = "current_thread")]
async fn o3_unadmitted_omit_send_only_matches_f_and_drops_abandoned_server_tool_use() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let drive = drive_ra("end_turn", true).await;
            let raw = o_body(&drive);
            assert!(!raw.is_empty(), "next Selected send captured a body");
            assert!(
                !raw.contains(&drive.abandoned_id),
                "abandoned server_tool_use id is absent"
            );
            assert!(
                !drive.omit_lost.is_empty() && drive.omit_lost.iter().all(|lost| *lost),
                "OmitSendOnly members are lost at native_search_history.rs:3379-3382, so the abandoned server_tool_use is not emitted: {:?}",
                drive.omit_lost
            );
            let messages = body_messages(raw);
            let dumped = serde_json::to_string(&messages).unwrap();
            assert!(
                !dumped.contains("\"type\":\"tool_result\""),
                "no tool_result for any id from the R-a turn"
            );
            assert_eq!(
                serde_json::to_string(&messages).unwrap(),
                drive.f_messages,
                "unadmitted R-a bytes equal the F projection"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn o4_abandoned_source_is_never_dispatched_again() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let drive = drive_ra("end_turn", true).await;
            assert_eq!(
                drive.count, 2,
                "one request for the turn plus one for the explicit next send"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn o5_omit_send_only_body_never_ends_on_the_abandoned_message() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let drive = drive_ra("end_turn", true).await;
            let messages = body_messages(o_body(&drive));
            let last = messages.last().expect("body has a message");
            assert_eq!(last["role"], "user");
            let rendered = last.to_string();
            assert!(
                rendered.contains("next selected prompt"),
                "the last user message is the real next prompt: {rendered}"
            );
            let k = messages
                .iter()
                .rposition(|message| message["role"] == "assistant")
                .expect("an assistant message precedes the prompt");
            assert!(k + 1 < messages.len());
            assert_eq!(messages[k + 1]["role"], "user");
            let following = messages[k + 1].to_string();
            assert!(
                !following.contains("[Continue]") && !following.contains("[Awaiting tool result]"),
                "the following user message is the turn prompt, not the encoder sentinel: {following}"
            );
            assert!(
                following.contains("next selected prompt"),
                "messages[k+1] is the real next prompt: {following}"
            );
            let dumped = serde_json::to_string(&messages).unwrap();
            assert!(!dumped.contains("\"type\":\"tool_result\""));
        })
        .await;
}

pub(crate) async fn ap_inactive_bytes() -> (String, String) {
    async fn leg(fidelity: bool) -> String {
        let (frames, _) = load_55("opus");
        let frames = if fidelity {
            fidelity_frames(frames)
        } else {
            frames
        };
        let server = MockInferenceServer::start().await.unwrap();
        server.set_capture_request_bytes(true);
        server.enqueue_response("/v1/messages", native_history_script(frames));
        server.enqueue_response("/v1/messages", native_history_script(plain_end_turn()));
        let session = NativeHistorySession::new(&server).await;
        session.sample().await;
        session.sample().await;
        let bodies = messages_raw_bodies(&server);
        assert!(bodies.len() >= 2, "Inactive twin sends a next request");
        bodies[1].clone()
    }
    (leg(false).await, leg(true).await)
}

fn ant_frames(content: &[Value]) -> Vec<Value> {
    let mut wire = vec![json!({"type":"message_start","message":{
        "id":"msg_k2","type":"message","role":"assistant","model":"claude-opus-5.5",
        "content":[],"stop_reason":null,"container":null,"stop_details":null,
        "usage":{"input_tokens":10,"output_tokens":0,"cache_read_input_tokens":2,
            "cache_creation_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":1,"ephemeral_1h_input_tokens":2},
            "output_tokens_details":{"thinking_tokens":1}}}})];
    for (index, block) in content.iter().enumerate() {
        let index = u32::try_from(index).unwrap();
        if block["type"] == "thinking" {
            wire.push(json!({"type":"content_block_start","index":index,"content_block":{"type":"thinking","thinking":"","signature":""}}));
            let mut delta = json!({"type":"thinking_delta","thinking":block["thinking"],"estimated_tokens":null});
            wire.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
            delta = json!({"type":"signature_delta","signature":block["signature"]});
            wire.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
        } else {
            wire.push(json!({"type":"content_block_start","index":index,"content_block":block}));
        }
        wire.push(json!({"type":"content_block_stop","index":index}));
    }
    wire.push(message_terminal("tool_use"));
    wire.push(json!({"type":"message_stop"}));
    wire
}

#[derive(Debug)]
struct K2InvoiceTool {
    name: &'static str,
}

impl xai_grok_tools::types::tool_metadata::ToolMetadata for K2InvoiceTool {
    xai_grok_tools::tool_contract! {
        input_schema: Self,
        llm_input_schema: Remote,
        side_effects: Unknown,
        replay_policy: Never,
        turn_scope: Owned,
        concurrency: WriteExclusive,
        surface_policy: Dynamic,
    }

    fn kind(&self) -> xai_grok_tools::types::tool::ToolKind {
        xai_grok_tools::types::tool::ToolKind::Other
    }
    fn tool_namespace(&self) -> xai_grok_tools::types::tool::ToolNamespace {
        xai_grok_tools::types::tool::ToolNamespace::GrokBuild
    }
    fn description_template(&self) -> &str {
        "Offline invoice tool"
    }
}

impl xai_tool_runtime::Tool for K2InvoiceTool {
    type Args = Value;
    type Output = xai_grok_tools::types::output::ToolOutput;
    fn id(&self) -> xai_tool_protocol::ToolId {
        xai_tool_protocol::ToolId::new(self.name).unwrap()
    }
    fn description(
        &self,
        _: &xai_tool_runtime::ListToolsContext,
    ) -> xai_tool_types::ToolDescription {
        xai_tool_types::ToolDescription::new(self.name, "Offline invoice tool")
    }
    async fn run(
        &self,
        _: xai_tool_runtime::ToolCallContext,
        _: Value,
    ) -> Result<Self::Output, xai_tool_runtime::ToolError> {
        Ok(xai_grok_tools::types::output::ToolOutput::Text(
            "offline invoice".into(),
        ))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn k2_test_admitted_keep_only_matches_ant_bytes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use xai_grok_sampling_types::conversation::native_search_history::*;
            let expected: Vec<Value> = serde_json::from_str(fixture_payload("ant-opus")).unwrap();
            let sonnet: Vec<Value> = serde_json::from_str(fixture_payload("ant-sonnet")).unwrap();
            assert_eq!(
                expected, sonnet,
                "bk_provider opus and sonnet messages[1].content are the same captured bytes"
            );
            let tool = expected
                .iter()
                .find(|block| block["type"] == "tool_use")
                .unwrap();
            let tool_id = tool["id"].as_str().unwrap();
            let server = MockInferenceServer::start().await.unwrap();
            server.set_capture_request_bytes(true);
            server.enqueue_response("/v1/messages", native_history_script(ant_frames(&expected)));
            server.enqueue_response("/v1/messages", native_history_script(plain_end_turn()));
            let session = NativeHistorySession::new(&server).await;
            let model = "claude-opus-5.5";
            let mut entry = entry_with_search_flag(model, true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            session.actor.models_manager.insert_test_entry(model, entry);
            session
                .actor
                .models_manager
                .set_current_model_id(acp::ModelId::new(model));
            let mut installed = session
                .actor
                .chat_state_handle
                .capture_transport_binding()
                .await
                .unwrap();
            installed.config.model = model.into();
            installed.config.supports_search_tool = true;
            installed.config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            session
                .actor
                .chat_state_handle
                .install_transport_binding(installed)
                .await
                .unwrap();
            let mut config = session
                .actor
                .chat_state_handle
                .get_sampling_config()
                .await
                .unwrap();
            config.model = model.into();
            config.supports_search_tool = true;
            session.actor.chat_state_handle.update_sampling_config(config);
            for name in ["issue_lumen_invoice", "void_lumen_invoice"] {
                session
                    .actor
                    .agent
                    .borrow()
                    .tool_bridge()
                    .register_mcp_tools(
                        name.into(),
                        K2InvoiceTool { name },
                        Some(json!({"type":"object","properties":{},"additionalProperties":false})),
                    )
                    .unwrap();
            }
            session
                .actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user(
                    "Work out the total, then issue the invoice.",
                ))
                .await;
            let (prepared, _) = session.actor.prepare_native_tool_candidates_timed().await;
            let candidates = u8_with_entry(
                session
                    .actor
                    .bridge_projection_for_turn(
                        Some(&prepared),
                        None,
                        child_tool_projection::ChildMessagingGrant::Ungranted,
                    )
                    .expect("capture tools project")
                    .candidates(),
            );
            let (mut request, binding) = session
                .actor
                .chat_state_handle
                .build_request_with_binding(
                    candidates,
                    None,
                    false,
                    None,
                    session.actor.session_id_string(),
                    "k2-request".into(),
                )
                .await
                .unwrap();
            let lease = session
                .actor
                .chat_state_handle
                .begin_native_capture_with_identity(
                    session.actor.session_id_string(),
                    "k2-request".into(),
                    1,
                    request.native_eligible_inputs.clone(),
                )
                .await
                .expect("k2 lease");
            session
                .actor
                .chat_state_handle
                .admit_producing_origin(
                    "k2-request".into(),
                    lease.clone(),
                    json!({
                        "status": "Known",
                        "version": 1,
                        "backend": "messages",
                        "model": "test-model",
                        "endpoint_path": "/v1/messages",
                    }),
                )
                .await
                .expect("test-only origin");
            session
                .actor
                .chat_state_handle
                .admit_qualification_receipt(
                    "k2-request".into(),
                    lease.clone(),
                    "offline-approved".into(),
                )
                .await
                .expect("test-only receipt");
            request.x_grok_turn_idx = Some("1".into());
            // The drainer revokes the capture view unless this request owns the turn.
            // A revoked view stores SourceOnly links, and checked_bound then refuses
            // the Keep. The production turn inserts the same ownership before submit.
            let request_id = xai_grok_sampler::RequestId::from("k2-request");
            session.actor.turn_stream_drained.lock().insert(
                request_id.clone(),
                super::StreamOwnership::with_waiter(None),
            );
            let captured = session
                .actor
                .sampler_handle
                .submit_and_collect_with_native_capture(
                    request_id,
                    request,
                    xai_grok_sampler::SamplerConfig {
                        base_url: binding.config.base_url.clone(),
                        model: binding.config.model.clone(),
                        api_key: Some("test-key".into()),
                        api_backend: xai_grok_sampler::ApiBackend::Messages,
                        max_completion_tokens: binding.config.max_completion_tokens,
                        ..Default::default()
                    },
                    lease,
                )
                .await;
            let (response, metrics) = captured.result.unwrap_or_else(|error| {
                panic!("admitted 5.5 keep turn completes: {error:?}")
            });
            session
                .actor
                .record_response_token_usage(&response, Some(metrics.time_to_last_byte_ms));
            // The append stamps view indices from the conversation length at the
            // Attempt event. Record the sealed items into those slots afterwards.
            tokio::time::timeout(NATIVE_TIMEOUT, async {
                loop {
                    if session.native_ended.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    session.native_end_processed.notified().await;
                }
            })
            .await
            .expect("k2 evidence appended");
            session
                .actor
                .record_response_items(response.items, response.usage.is_some())
                .await;
            session
                .actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::tool_result(
                    tool_id,
                    "invoice INV-0077 issued",
                ))
                .await;
            session
                .actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user(
                    "Invoice issued. Now void invoice INV-0012.",
                ))
                .await;
            let mut domain = replay_domain(&server);
            domain.model = model.into();
            domain.row = model.into();
            let actor = session.actor.clone();
            let mut salvage = length_salvage::LengthSalvage::new(None);
            let mut sampling = Default::default();
            let (outcome, actions, member_actions, finalized, validated) =
                super::switch_projection::HISTORY_S3_TEST_DOMAIN
                .scope(domain.clone(), async {
                    super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                        .scope(NativeHistoryRequirement::Selected, async {
                            actor
                                .session_turn_active
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            let owner = actor
                                .chat_state_handle
                                .register_native_history_owner(
                                    actor.session_id_string(),
                                    "k2-plan".into(),
                                    domain.clone(),
                                    NativeProjectionOwner::OwningPrimary,
                                    actor.session_turn_active.clone(),
                                )
                                .await
                                .expect("k2 owner");
                            let (prepared, _) = actor.prepare_native_tool_candidates_timed().await;
                            let candidates = actor
                                .bridge_projection_for_turn(
                                    Some(&prepared),
                                    None,
                                    child_tool_projection::ChildMessagingGrant::Ungranted,
                                )
                                .expect("k2 next tools project")
                                .candidates()
                                .with_history_entry(xai_chat_state::NativeHistoryEntry::captured(
                                    NativeHistoryRequirement::Selected,
                                    xai_chat_state::NativeHistoryEntryIntent::OwningPrimary(
                                        owner.token(),
                                    ),
                                ))
                                .expect("k2 history entry");
                            let (mut request, binding) = actor
                                .chat_state_handle
                                .build_request_with_binding(
                                    candidates,
                                    None,
                                    false,
                                    None,
                                    actor.session_id_string(),
                                    "k2-plan".into(),
                                )
                                .await
                                .expect("k2 bound_build");
                            let admission = request.search_admission.unwrap_or(
                                xai_grok_sampling_types::SearchAdmission {
                                    supports_search_tool: true,
                                    has_searchable_tools: true,
                                },
                            );
                            let route = TargetRoute::new(
                                xai_grok_sampling_types::ApiBackend::Messages,
                                Boundary::Vertex,
                                admission,
                            );
                            let preparation = request.native_bound_preparation.clone().unwrap();
                            let committed = actor
                                .chat_state_handle
                                .commit_native_history_projection(
                                    preparation,
                                    request.clone(),
                                    route,
                                )
                                .await
                                .expect("k2 commit");
                            let actions: Vec<String> = committed
                                .core
                                .decision
                                .groups
                                .iter()
                                .map(|group| format!("{:?}", group.action))
                                .collect();
                            let member_actions: Vec<String> = committed
                                .core
                                .decision
                                .members
                                .iter()
                                .map(|member| format!("{:?}", member.action))
                                .collect();
                            request.items = committed.send_after.clone();
                            let client = xai_grok_sampler::SamplingClient::new(
                                xai_grok_sampler::SamplerConfig {
                                    base_url: binding.config.base_url.clone(),
                                    model: binding.config.model.clone(),
                                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                                    api_key: Some("test-key".into()),
                                    max_completion_tokens: binding.config.max_completion_tokens,
                                    ..Default::default()
                                },
                            )
                            .unwrap();
                            let (normalized, encoded) = client
                                .finalize_conversation_messages(&request)
                                .expect("k2 finalize");
                            let carrier = xai_grok_sampling_types::conversation::native_search_history::NativeFinalCarrier::capture(
                                encoded.as_bytes().into(),
                            )
                            .unwrap();
                            let plan = xai_grok_sampling_types::conversation::native_search_history::NativeHistoryPlan::checked_bound(
                                committed.preparation.clone(),
                                committed.certificate.clone(),
                                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryPlanInput {
                                    record: committed.send_record.clone(),
                                    input_history_bytes: committed.send_before.clone(),
                                    ledger_bytes: committed.send_ledger_bytes.clone(),
                                    lowering_request: &normalized,
                                    post_history_bytes: serde_json::to_vec(&normalized.items).unwrap().into(),
                                    carrier: carrier.clone(),
                                    identities: Vec::new(),
                                    qualification: committed.core.accounting.qualification.clone(),
                                    core: committed.core.clone(),
                                },
                            );
                            let (finalized, validated) = match &plan {
                                Ok(plan) => {
                                    let ready = validate_native_history_plan(
                                        plan.context(),
                                        Some(plan),
                                        &carrier,
                                    );
                                    (
                                        format!("{plan:?}").contains("finalization: Some("),
                                        matches!(ready, Ok(NativeHistoryReady::OwningPrimary)),
                                    )
                                }
                                Err(error) => {
                                    panic!("k2 checked_bound: {error:?} actions={actions:?}")
                                }
                            };
                            drop(owner);
                            let outcome = actor
                                .process_conversation_turn_with_recovery(
                                    "k2-next",
                                    None,
                                    None,
                                    None,
                                    &mut salvage,
                                    &mut sampling,
                                )
                                .await;
                            actor
                                .session_turn_active
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                            (outcome, actions, member_actions, finalized, validated)
                        })
                        .await
                })
                .await;
            assert!(
                !actions.is_empty()
                    && actions.iter().all(|action| action == "Keep")
                    && !member_actions.is_empty()
                    && member_actions.iter().all(|action| action == "Keep"),
                "every group and member action is Keep, groups={actions:?} members={member_actions:?}"
            );
            assert!(
                !actions.iter().any(|action| action == "ContinueOriginal")
                    && !member_actions
                        .iter()
                        .any(|action| action == "ContinueOriginal"),
                "this fixture has no ContinueOriginal, groups={actions:?} members={member_actions:?}"
            );
            assert!(
                finalized,
                "checked_bound finalization is present for the Keep plan"
            );
            assert!(
                validated,
                "validate_native_history_plan(plan.context(), Some(&plan), &carrier) is Ok(NativeHistoryReady::OwningPrimary) with a Keep group, groups={actions:?}"
            );
            assert!(
                outcome.is_ok(),
                "Selected keep send is Ok: {}",
                outcome.as_ref().err().map(|error| format!(
                    "{} data={}",
                    error.message,
                    error.data.as_ref().map(|data| data.to_string()).unwrap_or_default()
                )).unwrap_or_default()
            );
            let raw = messages_raw_bodies(&server)
                .into_iter()
                .rev()
                .find(|body| !body.is_empty())
                .expect("k2 next body");
            let body: Value = serde_json::from_str(&raw).unwrap();
            let actual = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["role"] == "assistant")
                .expect("kept assistant")["content"]
                .as_array()
                .unwrap()
                .clone();
            let strip_caller = |block: &Value| {
                let mut block = block.clone();
                if block["type"] == "tool_use" {
                    block.as_object_mut().unwrap().remove("caller");
                }
                block
            };
            let got: Vec<_> = actual.iter().map(strip_caller).collect();
            let want: Vec<_> = expected.iter().map(strip_caller).collect();
            assert_eq!(
                got, want,
                "Keep discovery and thinking raws stay in arrival order; client tool_use compared without caller: the fork re-encodes it with caller None by design, messages.rs:1308-1314"
            );
            assert_eq!(server.messages_request_count(), 2);
        })
        .await;
}
