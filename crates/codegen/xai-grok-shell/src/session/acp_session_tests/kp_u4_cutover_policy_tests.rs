// kp-u4 cutover policy tests: ruling 2 demote (B1-B5), ruling 8/8.1/9/10/14
// session form latch and positional thinking cut (f1-f6, f3b, side-call SC).

fn kpu4_assert_ok(outcome: &Result<super::types::TurnOutcome, acp::Error>, label: &str) {
    if let Err(error) = outcome {
        panic!("{label}: {error}");
    }
}

fn kpu4_has_raw_server_tool_use(body: &Value) -> bool {
    let serialized = serde_json::to_string(body).unwrap_or_default();
    body_has_raw_server_tool_use(&serialized)
}

// Complete the historical call made by kpu3_server_discovery. A pending call
// requires a live source lease, which the latch fixtures deliberately lack.
fn kpu4_server_result() -> ConversationItem {
    ConversationItem::Discovery {
        item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(
            serde_json::json!({
                "type": "tool_search_tool_result",
                "tool_use_id": "srvtoolu_kpu3",
                "content": {"type": "tool_search_tool_search_result", "tool_references": []}
            }),
        )
        .expect("completed historical server search"),
    }
}

fn kpu4_malformed_server_discovery(query: &str) -> ConversationItem {
    ConversationItem::Discovery {
        item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(
            serde_json::json!({
                "type": "server_tool_use",
                "id": "srvtoolu_kpu4_malformed",
                "name": "tool_search_tool_regex",
                "input": {"query": query},
                "unexpected_raw_field": "breaks-round-trip"
            }),
        )
        .expect("kpu4 malformed server discovery"),
    }
}

fn kpu4_signed_reasoning(id: &str, signature: &str, summary_text: &str) -> ConversationItem {
    ConversationItem::Reasoning(
        xai_grok_sampling_types::rs::ReasoningItem {
            id: Some(id.to_owned()),
            summary: vec![xai_grok_sampling_types::rs::SummaryPart::SummaryText(
                xai_grok_sampling_types::rs::SummaryTextContent {
                    text: summary_text.to_owned(),
                },
            )],
            content: None,
            encrypted_content: Some(signature.to_owned()),
            status: None,
        }
        .into(),
    )
}

/// Real Messages SSE response carrying:
///   thinking(T0) -> server_tool_use -> tool_search_tool_result -> thinking(T1) -> text.
fn kpu4_thinking_discovery_thinking_sse(
    model: &str,
    tool_use_id: &str,
    sig_before: &str,
    sig_after: &str,
    text: &str,
) -> ScriptedResponse {
    let frames = vec![
        json!({"type":"message_start","message":{
            "id":"msg_kpu4_think_disc","type":"message","role":"assistant","model":model,
            "content":[],"stop_reason":null,"usage":{"input_tokens":15,"output_tokens":0}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"thinking","thinking":"","signature":""
        }}),
        json!({"type":"content_block_delta","index":0,"delta":{
            "type":"thinking_delta","thinking":"t0 thinking before search"
        }}),
        json!({"type":"content_block_delta","index":0,"delta":{
            "type":"signature_delta","signature":sig_before
        }}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"server_tool_use","id":tool_use_id,"name":"tool_search_tool_bm25","input":{}
        }}),
        json!({"type":"content_block_delta","index":1,"delta":{
            "type":"input_json_delta","partial_json":"{\"query\":\"warehouse\"}"
        }}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{
            "type":"tool_search_tool_result","tool_use_id":tool_use_id,
            "content":{"type":"tool_search_tool_search_result","tool_references":[
                {"type":"tool_reference","tool_name":"warehouse_lookup"}]}
        }}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"content_block_start","index":3,"content_block":{
            "type":"thinking","thinking":"","signature":""
        }}),
        json!({"type":"content_block_delta","index":3,"delta":{
            "type":"thinking_delta","thinking":"t1 thinking after search"
        }}),
        json!({"type":"content_block_delta","index":3,"delta":{
            "type":"signature_delta","signature":sig_after
        }}),
        json!({"type":"content_block_stop","index":3}),
        json!({"type":"content_block_start","index":4,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":4,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":4}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{
            "input_tokens":15,"output_tokens":8
        }}),
        json!({"type":"message_stop"}),
    ];
    native_history_script(frames)
}

async fn kpu4_restore_searchable_tools(actor: &Arc<SessionActor>) {
    actor.agent.replace(
        super::support::test_agent_with_tools(vec![
            xai_grok_tools::registry::types::ToolConfig::for_tool::<
                xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
            >()
            .with_name("warehouse_lookup"),
        ])
        .await,
    );
}

async fn kpu4_configure_messages_row(
    actor: &Arc<SessionActor>,
    server: &xai_grok_test_support::MockInferenceServer,
    model_slug: &str,
) {
    let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
    sampling.model = model_slug.to_owned();
    sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    sampling.supports_search_tool = true;
    sampling.base_url = server.url();
    actor.chat_state_handle.update_sampling_config(sampling);
    let _ = actor.chat_state_handle.get_sampling_config().await;
    let mut entry = super::support::entry_with_search_flag(model_slug, true);
    entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    entry.api_base_url = Some(server.url());
    entry.api_key = Some("test-key".into());
    actor.models_manager.insert_test_entry(model_slug, entry);
}

async fn kpu4_flush_persistence(session: &NativeHistorySession) {
    let (respond_to, ack) = tokio::sync::oneshot::channel();
    session
        .persistence
        .tx
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .expect("persistence alive");
    ack.await
        .expect("flush ack recv")
        .expect("flush ack ok");
}

fn kpu4_request_body_containing(
    server: &xai_grok_test_support::MockInferenceServer,
    needle: &str,
) -> Value {
    server
        .requests()
        .into_iter()
        .filter_map(|request| request.body)
        .find(|body| {
            serde_json::to_string(body)
                .unwrap_or_default()
                .contains(needle)
        })
        .unwrap_or_else(|| panic!("expected wire request containing {needle:?}"))
}

fn kpu4_all_request_bodies_containing(
    server: &xai_grok_test_support::MockInferenceServer,
    needle: &str,
) -> Vec<Value> {
    server
        .requests()
        .into_iter()
        .filter_map(|request| request.body)
        .filter(|body| {
            serde_json::to_string(body)
                .unwrap_or_default()
                .contains(needle)
        })
        .collect()
}

async fn kpu4_run_compact_ok(
    actor: &Arc<SessionActor>,
    server: &xai_grok_test_support::MockInferenceServer,
) {
    server.enqueue_response("/v1/messages", kp_bud_summary());
    let window = actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .map(|cfg| cfg.context_window.get())
        .unwrap_or(200_000);
    let result = actor
        .run_compact_only(
            super::compaction::AutoCompactTriggerInfo {
                tokens_used: window,
                context_window: window,
                percentage: 100,
                reason_override: None,
            },
            false,
        )
        .await;
    assert!(result.is_ok(), "compaction must succeed: {result:?}");
}

/// B1 (ruling 2 + ruling 4): client-kind discovery and unroundtrippable
/// server-kind discovery both demote Selected to Inactive without mixing raw
/// and D2 blocks, producing the same messages as a control Inactive turn.
#[test]
fn kpu4_b1_client_and_unroundtrippable_discovery_demote_without_mix() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive;
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                // Arm 1: mixed client-kind + server-kind discovery.
                {
                    let server = xai_grok_test_support::MockInferenceServer::start()
                        .await
                        .expect("mock server");
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("b1 client demoted"),
                    );
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("b1 client control"),
                    );
                    let session = stale_history_session(&server).await;
                    let actor = session.actor.clone();
                    actor
                        .chat_state_handle
                        .push_user_message_and_ack(kpu3_server_discovery("b1-srv"))
                        .await;
                    actor
                        .chat_state_handle
                        .push_user_message_and_ack(kpu3_client_discovery("b1-cli"))
                        .await;
                    kpu3_reset_counts();
                    let outcome =
                        run_native_history_prompt(&actor, "kpu4 b1 client prompt", "kpu4-b1-cli")
                            .await;
                    kpu4_assert_ok(&outcome, "b1 client arm sends");
                    let mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement));
                    assert_eq!(mode, Some(Inactive), "b1 client arm demotes to Inactive");
                    let body = kpu4_request_body_containing(&server, "kpu4 b1 client prompt");
                    let body_s = serde_json::to_string(&body).unwrap();
                    assert!(
                        !kpu4_has_raw_server_tool_use(&body),
                        "b1 client arm must not emit raw server_tool_use: {body_s}"
                    );
                    assert!(
                        !body_s.contains("tool_search_tool_result"),
                        "b1 client arm must not mix raw results: {body_s}"
                    );
                    assert!(
                        !body_s.contains("invalid native Messages history"),
                        "b1 client arm must not emit Unknown: {body_s}"
                    );

                    // Control Inactive session with identical history.
                    let ctrl = stale_history_session(&server).await;
                    let ctrl_actor = ctrl.actor.clone();
                    ctrl_actor
                        .chat_state_handle
                        .push_user_message_and_ack(kpu3_server_discovery("b1-srv"))
                        .await;
                    ctrl_actor
                        .chat_state_handle
                        .push_user_message_and_ack(kpu3_client_discovery("b1-cli"))
                        .await;
                    let ctrl_outcome = super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                        .scope(
                            Inactive,
                            run_native_history_prompt(
                                &ctrl_actor,
                                "kpu4 b1 client prompt",
                                "kpu4-b1-cli-ctrl",
                            ),
                        )
                        .await;
                    kpu4_assert_ok(&ctrl_outcome, "b1 client control sends");
                    let all_bodies =
                        kpu4_all_request_bodies_containing(&server, "kpu4 b1 client prompt");
                    assert_eq!(all_bodies.len(), 2, "expected demoted and control requests");
                    assert_eq!(
                        all_bodies[0]["messages"], all_bodies[1]["messages"],
                        "b1 client arm messages must match control Inactive byte-for-byte"
                    );
                }

                // Arm 2: malformed server-kind discovery whose raw JSON fails round-trip.
                {
                    let server = xai_grok_test_support::MockInferenceServer::start()
                        .await
                        .expect("mock server");
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("b1 malformed demoted"),
                    );
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("b1 malformed control"),
                    );
                    let session = stale_history_session(&server).await;
                    let actor = session.actor.clone();
                    actor
                        .chat_state_handle
                        .push_user_message_and_ack(kpu4_malformed_server_discovery("b1-bad-raw"))
                        .await;
                    kpu3_reset_counts();
                    let outcome = run_native_history_prompt(
                        &actor,
                        "kpu4 b1 malformed prompt",
                        "kpu4-b1-malformed",
                    )
                    .await;
                    kpu4_assert_ok(
                        &outcome,
                        "KPU4_B1_MALFORMED_DEMOTE: malformed server-kind arm must demote and send cleanly",
                    );
                    let mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement));
                    assert_eq!(
                        mode,
                        Some(Inactive),
                        "KPU4_B1_MALFORMED_MODE: malformed server-kind raw must demote to Inactive"
                    );
                    let body = kpu4_request_body_containing(&server, "kpu4 b1 malformed prompt");
                    let body_s = serde_json::to_string(&body).unwrap();
                    assert!(
                        !kpu4_has_raw_server_tool_use(&body),
                        "b1 malformed arm must not emit raw server_tool_use: {body_s}"
                    );
                    assert!(
                        !body_s.contains("invalid native Messages history"),
                        "b1 malformed arm must not emit Unknown: {body_s}"
                    );

                    // Control Inactive session with identical malformed history.
                    let ctrl = stale_history_session(&server).await;
                    let ctrl_actor = ctrl.actor.clone();
                    ctrl_actor
                        .chat_state_handle
                        .push_user_message_and_ack(kpu4_malformed_server_discovery("b1-bad-raw"))
                        .await;
                    let ctrl_outcome = super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                        .scope(
                            Inactive,
                            run_native_history_prompt(
                                &ctrl_actor,
                                "kpu4 b1 malformed prompt",
                                "kpu4-b1-malformed-ctrl",
                            ),
                        )
                        .await;
                    kpu4_assert_ok(&ctrl_outcome, "b1 malformed control sends");
                    let all_bodies =
                        kpu4_all_request_bodies_containing(&server, "kpu4 b1 malformed prompt");
                    assert_eq!(all_bodies.len(), 2, "expected demoted and control requests");
                    assert_eq!(
                        all_bodies[0]["messages"], all_bodies[1]["messages"],
                        "b1 malformed arm messages must match control Inactive byte-for-byte"
                    );
                }
            });
        });
    });
}

/// B2 (ruling 2 sticky across retries): once a prompt turn settles its mode,
/// a StaleHistoryRace retry reuses that stored mode even if a concurrent write
/// changes what the selector would now return. Kills `m07-not-sticky-on-retry`.
#[test]
fn kpu4_b2_stale_retry_keeps_the_stored_mode() {
    use super::switch_projection::{NativeHistoryBeforeFinalize, NATIVE_HISTORY_BEFORE_FINALIZE};
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected;
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("b2 retry ok"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                kpu3_reset_counts();
                let slot = std::rc::Rc::new(std::cell::RefCell::new(
                    std::collections::VecDeque::from([
                        NativeHistoryBeforeFinalize::AppendClientDiscovery,
                    ]),
                ));
                let _outcome = NATIVE_HISTORY_BEFORE_FINALIZE
                    .scope(
                        slot,
                        run_native_history_prompt(&actor, "kpu4 b2 sticky retry", "kpu4-b2"),
                    )
                    .await;
                let modes: Vec<_> = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().iter().map(|row| row.requirement).collect());
                assert!(
                    modes.len() >= 2,
                    "expected initial attempt and retry build, got {modes:?}"
                );
                assert_eq!(modes[0], Selected, "attempt 1 settled Selected");
                assert_eq!(
                    modes[1], Selected,
                    "KPU4_B2_STICKY_RETRY: retry must reuse stored Selected mode, not re-decide: {modes:?}"
                );
            });
        });
    });
}

/// B3 (ruling 2 + ruling 8): server-only discovery with a clear latch stays
/// Selected and emits raw blocks, both on a fresh session and after compaction
/// over a Selected native checkpoint.
#[test]
fn kpu4_b3_server_only_discovery_with_clear_latch_is_selected_raw() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected;
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    messages_discovery_pair_sse("b3 seed search"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("b3 fresh raw replay ok"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::system("b3 system prompt"))
                    .await;

                // Turn 0: Selected search turn produces server-kind Discovery pair + native checkpoint.
                let seed =
                    run_native_history_prompt(&actor, "kpu4 b3 seed search", "kpu4-b3-seed").await;
                kpu4_assert_ok(&seed, "b3 seed turn sends");

                // Arm 1: fresh session with clear latch replays server-kind pair raw.
                kpu3_reset_counts();
                let fresh =
                    run_native_history_prompt(&actor, "kpu4 b3 fresh prompt", "kpu4-b3-fresh")
                        .await;
                kpu4_assert_ok(&fresh, "b3 fresh arm sends");
                let fresh_mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(fresh_mode, Some(Selected), "b3 fresh arm must be Selected");
                let fresh_body = kpu4_request_body_containing(&server, "kpu4 b3 fresh prompt");
                assert!(
                    kpu4_has_raw_server_tool_use(&fresh_body),
                    "b3 fresh arm must emit raw server_tool_use: {fresh_body}"
                );

                // Arm 2: compact over the Selected native checkpoint, run a new
                // Selected search turn, and verify the follow-up replays raw.
                kpu4_run_compact_ok(&actor, &server).await;
                server.enqueue_response(
                    "/v1/messages",
                    messages_discovery_pair_sse("b3 post-compact search"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("b3 post-compact raw replay ok"),
                );
                let post_seed = run_native_history_prompt(
                    &actor,
                    "kpu4 b3 post-compact seed",
                    "kpu4-b3-post-seed",
                )
                .await;
                kpu4_assert_ok(&post_seed, "b3 post-compact seed sends");
                kpu3_reset_counts();
                let post = run_native_history_prompt(
                    &actor,
                    "kpu4 b3 post-compact prompt",
                    "kpu4-b3-post",
                )
                .await;
                kpu4_assert_ok(&post, "b3 post-compact arm sends");
                let post_mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(
                    post_mode,
                    Some(Selected),
                    "b3 post-compact arm must be Selected"
                );
                let post_body =
                    kpu4_request_body_containing(&server, "kpu4 b3 post-compact prompt");
                assert!(
                    kpu4_has_raw_server_tool_use(&post_body),
                    "b3 post-compact arm must emit raw server_tool_use: {post_body}"
                );
            });
        });
    });
}

/// B4 (operator 05:21 ET ruling): a demoted session stays Inactive across
/// multiple admitted turns and never arms `force_compact` or triggers a
/// compaction; normal compaction re-enables Selected. Kills `m06-forced-compaction`.
#[test]
fn kpu4_b4_stays_inactive_until_compaction_nothing_forces_one() {
    use std::sync::atomic::Ordering;
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
        Inactive, Selected,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                for text in ["b4 t1", "b4 t2", "b4 t3"] {
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse(text),
                    );
                }
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::system("b4 system prompt"))
                    .await;
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(kpu3_client_discovery("b4-client"))
                    .await;

                for (prompt, id) in [
                    ("kpu4 b4 turn 1", "kpu4-b4-1"),
                    ("kpu4 b4 turn 2", "kpu4-b4-2"),
                    ("kpu4 b4 turn 3", "kpu4-b4-3"),
                ] {
                    kpu3_reset_counts();
                    let res = run_native_history_prompt(&actor, prompt, id).await;
                    kpu4_assert_ok(&res, id);
                    let mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement));
                    assert_eq!(mode, Some(Inactive), "{id} must stay Inactive");
                    let body = kpu4_request_body_containing(&server, prompt);
                    assert!(
                        !kpu4_has_raw_server_tool_use(&body),
                        "{id} must emit D2, not raw"
                    );
                    assert!(
                        !actor.compaction.force_compact.load(Ordering::Relaxed),
                        "KPU4_B4_NO_FORCED_COMPACT: {id} must not arm force_compact"
                    );
                    assert_eq!(
                        actor.compaction.count.load(Ordering::Relaxed),
                        0,
                        "KPU4_B4_NO_COMPACTION_RUN: {id} must not trigger compaction"
                    );
                }

                // Normal manual compaction drops the client-kind discovery and clears the latch.
                kpu4_run_compact_ok(&actor, &server).await;
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("b4 t4 selected"),
                );
                kpu3_reset_counts();
                let t4 = run_native_history_prompt(&actor, "kpu4 b4 turn 4", "kpu4-b4-4").await;
                kpu4_assert_ok(&t4, "b4 turn 4 sends");
                let mode4 = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(
                    mode4,
                    Some(Selected),
                    "b4 turn 4 after normal compaction must re-enter Selected"
                );
            });
        });
    });
}

/// f1 (ruling 8): once an Inactive primary send carries any Discovery item,
/// the session latches to Inactive even when searchable tools are restored,
/// until a compaction clears the latch. Kills `m01-no-latch` and `noClear`.
#[test]
fn kpu4_f1_inactive_search_latches_until_compaction() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
        Inactive, Selected,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    messages_discovery_pair_sse("f1 seed search"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("f1 t1 inactive"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("f1 t2 latched"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::system("f1 system prompt"))
                    .await;

                // Seed turn: real Selected search produces server-kind Discovery + native checkpoint.
                let seed =
                    run_native_history_prompt(&actor, "kpu4 f1 seed", "kpu4-f1-seed").await;
                kpu4_assert_ok(&seed, "f1 seed sends");

                // Turn 1: bridge-only -> Inactive -> sends Discovery D2 -> sets latch.
                kpu3_bridge_only(&actor).await;
                kpu3_reset_counts();
                let t1 = run_native_history_prompt(&actor, "kpu4 f1 turn 1", "kpu4-f1-1").await;
                kpu4_assert_ok(&t1, "f1 turn 1 sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Inactive),
                    "f1 turn 1 is Inactive"
                );

                // Turn 2: restore searchable tools -> must STILL be Inactive (latched!).
                kpu4_restore_searchable_tools(&actor).await;
                kpu3_reset_counts();
                let t2 = run_native_history_prompt(&actor, "kpu4 f1 turn 2", "kpu4-f1-2").await;
                kpu4_assert_ok(&t2, "f1 turn 2 sends");
                let mode2 = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(
                    mode2,
                    Some(Inactive),
                    "KPU4_F1_LATCHED: turn 2 must be Inactive (latched)"
                );
                let body2 = kpu4_request_body_containing(&server, "kpu4 f1 turn 2");
                assert!(
                    !kpu4_has_raw_server_tool_use(&body2),
                    "KPU4_F1_D2_BYTES: turn 2 must emit D2 bytes while latched: {body2}"
                );

                // Compaction drops Discovery and clears the latch.
                kpu4_run_compact_ok(&actor, &server).await;

                // Turn 3: now Selected!
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("f1 t3 selected"),
                );
                kpu3_reset_counts();
                let t3 = run_native_history_prompt(&actor, "kpu4 f1 turn 3", "kpu4-f1-3").await;
                kpu4_assert_ok(&t3, "f1 turn 3 sends");
                let mode3 = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(
                    mode3,
                    Some(Selected),
                    "KPU4_F1_CLEARED_AFTER_COMPACT: turn 3 after compaction must be Selected"
                );
            });
        });
    });
}

/// f2 (ruling 8 resume restore): a resumed pre-port session (no latch recorded
/// in `summary.json`) carrying Discovery conservatively counts as latched until
/// compaction clears it. Also verifies post-port `ResumePost` verbatim restore.
/// Kills `m01`/`m09` (noGate) and `resumeLoses`.
#[test]
fn kpu4_f2_resumed_preport_session_with_discovery_is_latched_until_compaction() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
        Inactive, Selected,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                // Helper: run one Selected search turn on a real disk-backed session,
                // flush persistence, patch `summary.json`'s `native_form_latch`, and resume.
                let seed_and_resume = |latch_field: Option<Value>| async move {
                    let server = xai_grok_test_support::MockInferenceServer::start()
                        .await
                        .expect("mock server");
                    server.enqueue_response(
                        "/v1/messages",
                        messages_discovery_pair_sse("f2 seed search"),
                    );
                    let session = stale_history_session(&server).await;
                    let actor = session.actor.clone();
                    actor
                        .chat_state_handle
                        .push_user_message_and_ack(ConversationItem::system("f2 system prompt"))
                        .await;
                    let seed =
                        run_native_history_prompt(&actor, "kpu4 f2 seed", "kpu4-f2-seed").await;
                    kpu4_assert_ok(&seed, "f2 seed sends");
                    kpu4_flush_persistence(&session).await;

                    let summary_path = session.directory.path().join("summary.json");
                    let mut summary_json: Value = serde_json::from_slice(
                        &std::fs::read(&summary_path).expect("read summary"),
                    )
                    .expect("parse summary");
                    if let Some(obj) = summary_json.as_object_mut() {
                        match latch_field {
                            None => {
                                obj.remove("native_form_latch");
                            }
                            Some(val) => {
                                obj.insert("native_form_latch".to_string(), val);
                            }
                        }
                    }
                    std::fs::write(
                        &summary_path,
                        serde_json::to_vec_pretty(&summary_json).unwrap(),
                    )
                    .expect("write patched summary");

                    drop(actor);
                    let resumed = NativeHistorySession::resume(&server, session).await;
                    let resumed_actor = resumed.actor.clone();
                    kpu4_restore_searchable_tools(&resumed_actor).await;
                    kpu4_configure_messages_row(&resumed_actor, &server, "test").await;
                    (server, resumed)
                };

                // Sub-case 1: Pre-port resume (summary.json omits native_form_latch).
                {
                    let (server, resumed) = seed_and_resume(None).await;
                    let actor = resumed.actor.clone();
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("f2 preport t1"),
                    );
                    kpu3_reset_counts();
                    let t1 =
                        run_native_history_prompt(&actor, "kpu4 f2 preport t1", "kpu4-f2-1").await;
                    kpu4_assert_ok(&t1, "f2 turn 1 sends");
                    let mode1 = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement));
                    assert_eq!(
                        mode1,
                        Some(Inactive),
                        "KPU4_F2_RESUME_PRE_LATCHED: pre-port resumed session with Discovery must be Inactive"
                    );
                    let body1 = kpu4_request_body_containing(&server, "kpu4 f2 preport t1");
                    assert!(
                        !kpu4_has_raw_server_tool_use(&body1),
                        "KPU4_F2_PREPORT_D2: pre-port resumed turn 1 must emit D2 bytes: {body1}"
                    );

                    // Compaction drops Discovery and clears the latch -> Turn 2 is Selected.
                    kpu4_run_compact_ok(&actor, &server).await;
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("f2 preport t2"),
                    );
                    kpu3_reset_counts();
                    let t2 =
                        run_native_history_prompt(&actor, "kpu4 f2 preport t2", "kpu4-f2-2").await;
                    kpu4_assert_ok(&t2, "f2 turn 2 sends");
                    let mode2 = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement));
                    assert_eq!(
                        mode2,
                        Some(Selected),
                        "KPU4_F2_CLEARED_AFTER_COMPACT: turn 2 after compaction must be Selected"
                    );
                }

                // Sub-case 2: Post-port resume with recorded clear latch restores Selected.
                {
                    let (server, resumed) =
                        seed_and_resume(Some(serde_json::json!({ "d2_sent_since_cut": false })))
                            .await;
                    let actor = resumed.actor.clone();
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("f2 postport clear"),
                    );
                    kpu3_reset_counts();
                    let t1 = run_native_history_prompt(
                        &actor,
                        "kpu4 f2 postport clear t1",
                        "kpu4-f2-post-clear",
                    )
                    .await;
                    kpu4_assert_ok(&t1, "f2 post-port clear turn sends");
                    let mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement));
                    assert_eq!(
                        mode,
                        Some(Selected),
                        "KPU4_F2_RESUME_POST_CLEAR: post-port recorded clear latch restores Selected"
                    );
                }

                // Sub-case 3: Post-port resume with recorded latched bit restores Inactive.
                {
                    let (server, resumed) =
                        seed_and_resume(Some(serde_json::json!({ "d2_sent_since_cut": true })))
                            .await;
                    let actor = resumed.actor.clone();
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("f2 postport latched"),
                    );
                    kpu3_reset_counts();
                    let t1 = run_native_history_prompt(
                        &actor,
                        "kpu4 f2 postport latched t1",
                        "kpu4-f2-post-latched",
                    )
                    .await;
                    kpu4_assert_ok(&t1, "f2 post-port latched turn sends");
                    let mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement));
                    assert_eq!(
                        mode,
                        Some(Inactive),
                        "KPU4_F2_RESUME_POST_LATCHED: post-port recorded latched bit restores Inactive"
                    );
                }
            });
        });
    });
}

/// f3 (ruling 8): raw -> D2 flip at prompt start omits thinking positioned
/// after the first flipped Discovery (`T1`), keeps earlier thinking (`T0`),
/// latches `d2_sent_since_cut`, and keeps both the latch and the cut on turn 3.
/// Kills `m03-latch-from-history-boundary` and `m08-no-thinking-cut`.
#[test]
fn kpu4_f3_raw_to_d2_cuts_thinking_and_latches() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
        Inactive, Selected,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    kpu4_thinking_discovery_thinking_sse(
                        "claude-sonnet-4-6",
                        "srvtoolu_f3",
                        "sig_KPU4_F3_T0_KEEP",
                        "sig_KPU4_F3_T1_CUT",
                        "f3 seed answer",
                    ),
                );
                for text in ["f3 t1 selected", "f3 t2 flip", "f3 t3 latched"] {
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse(text),
                    );
                }
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                kpu4_configure_messages_row(&actor, &server, "claude-sonnet-4-6").await;
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::system("f3 system prompt"))
                    .await;

                // Seed turn (Selected): response produces T0, server Discovery pair, T1, assistant.
                let seed =
                    run_native_history_prompt(&actor, "kpu4 f3 seed", "kpu4-f3-seed").await;
                kpu4_assert_ok(&seed, "f3 seed sends");

                // Turn 1: Selected (raw discovery, both T0 and T1 replayed).
                kpu3_reset_counts();
                let t1 = run_native_history_prompt(&actor, "kpu4 f3 turn 1", "kpu4-f3-1").await;
                kpu4_assert_ok(&t1, "f3 turn 1 sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Selected),
                    "f3 turn 1 must be Selected"
                );
                let body1 = kpu4_request_body_containing(&server, "kpu4 f3 turn 1");
                let body1_s = serde_json::to_string(&body1).unwrap();
                assert!(
                    kpu4_has_raw_server_tool_use(&body1),
                    "f3 turn 1 must send raw server_tool_use: {body1_s}"
                );
                assert!(
                    body1_s.contains("sig_KPU4_F3_T0_KEEP")
                        && body1_s.contains("sig_KPU4_F3_T1_CUT"),
                    "f3 turn 1 replays both T0 and T1: {body1_s}"
                );

                // Turn 2: bridge-only -> Inactive (raw -> D2 flip). T0 kept, T1 cut.
                kpu3_bridge_only(&actor).await;
                kpu3_reset_counts();
                let t2 = run_native_history_prompt(&actor, "kpu4 f3 turn 2", "kpu4-f3-2").await;
                kpu4_assert_ok(&t2, "f3 turn 2 sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Inactive),
                    "f3 turn 2 must be Inactive"
                );
                let body2 = kpu4_request_body_containing(&server, "kpu4 f3 turn 2");
                let body2_s = serde_json::to_string(&body2).unwrap();
                assert!(
                    !kpu4_has_raw_server_tool_use(&body2),
                    "f3 turn 2 must send D2, not raw: {body2_s}"
                );
                assert!(
                    body2_s.contains("sig_KPU4_F3_T0_KEEP"),
                    "KPU4_F3_KEEP_T0: T0 before flipped Discovery must be kept: {body2_s}"
                );
                assert!(
                    !body2_s.contains("sig_KPU4_F3_T1_CUT"),
                    "KPU4_F3_CUT_T1: T1 after flipped Discovery must be omitted on turn 2: {body2_s}"
                );

                // Turn 3: searchable tools restored -> must stay Inactive (latched; kills m03!)
                // and T1 must stay cut.
                kpu4_restore_searchable_tools(&actor).await;
                kpu3_reset_counts();
                let t3 = run_native_history_prompt(&actor, "kpu4 f3 turn 3", "kpu4-f3-3").await;
                kpu4_assert_ok(&t3, "f3 turn 3 sends");
                let mode3 = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(
                    mode3,
                    Some(Inactive),
                    "KPU4_F3_TURN3_LATCHED: turn 3 must stay Inactive (not derived from history_boundary)"
                );
                let body3 = kpu4_request_body_containing(&server, "kpu4 f3 turn 3");
                let body3_s = serde_json::to_string(&body3).unwrap();
                assert!(
                    !kpu4_has_raw_server_tool_use(&body3),
                    "f3 turn 3 must emit D2: {body3_s}"
                );
                assert!(
                    body3_s.contains("sig_KPU4_F3_T0_KEEP"),
                    "f3 turn 3 keeps T0: {body3_s}"
                );
                assert!(
                    !body3_s.contains("sig_KPU4_F3_T1_CUT"),
                    "KPU4_F3_TURN3_CUT_PERSISTS: T1 must remain omitted on turn 3: {body3_s}"
                );
            });
        });
    });
}

/// f3b (ruling 14 + post-t4'' interaction): ruling 8's thinking cut is purely
/// positional — an owner-None reasoning block whose immediate assistant has
/// `model_id: None` (forwarded past R8 by a later Claude assistant) is omitted
/// on turn 2 and turn 3 like any other post-cut thinking block.
#[test]
fn kpu4_f3b_cut_omits_owner_none_block() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
        Inactive, Selected,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    kpu4_thinking_discovery_thinking_sse(
                        "claude-sonnet-4-6",
                        "srvtoolu_f3b",
                        "sig_KPU4_F3B_T0_KEEP",
                        "sig_KPU4_F3B_T1_AFTER",
                        "f3b seed answer",
                    ),
                );
                for text in ["f3b t1", "f3b t2", "f3b t3"] {
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse(text),
                    );
                }
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                kpu4_configure_messages_row(&actor, &server, "claude-sonnet-4-6").await;
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::system("f3b system prompt"))
                    .await;

                // Seed turn (Selected) creates real server Discovery + T0.
                let seed =
                    run_native_history_prompt(&actor, "kpu4 f3b seed", "kpu4-f3b-seed").await;
                kpu4_assert_ok(&seed, "f3b seed sends");

                // Append an owner-None reasoning block followed by a neutral Assistant
                // (model_id: None) and then a later Claude Assistant so forward_owner_models
                // forwards it past R8.
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(kpu4_signed_reasoning(
                        "rs_f3b_owner_none",
                        "sig_KPU4_F3B_OWNER_NONE_CUT",
                        "owner-none after search",
                    ))
                    .await;
                actor
                    .chat_state_handle
                    .push_assistant_response(ConversationItem::assistant("neutral no model_id"));
                actor
                    .chat_state_handle
                    .push_assistant_response(ConversationItem::assistant_with_model(
                        "later claude assistant",
                        "claude-sonnet-4-6",
                    ));
                let _ = actor.chat_state_handle.get_conversation().await;

                // Turn 1: Selected — confirm R8 forwards the owner-None block before the flip.
                kpu3_reset_counts();
                let t1 = run_native_history_prompt(&actor, "kpu4 f3b turn 1", "kpu4-f3b-1").await;
                kpu4_assert_ok(&t1, "f3b turn 1 sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Selected)
                );
                let body1_s =
                    serde_json::to_string(&kpu4_request_body_containing(&server, "kpu4 f3b turn 1"))
                        .unwrap();
                assert!(
                    body1_s.contains("sig_KPU4_F3B_OWNER_NONE_CUT"),
                    "setup: R8 must forward the owner-None block before the flip: {body1_s}"
                );

                // Turn 2: raw -> D2 flip -> positional cut MUST omit the owner-None block.
                kpu3_bridge_only(&actor).await;
                kpu3_reset_counts();
                let t2 = run_native_history_prompt(&actor, "kpu4 f3b turn 2", "kpu4-f3b-2").await;
                kpu4_assert_ok(&t2, "f3b turn 2 sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Inactive)
                );
                let body2_s =
                    serde_json::to_string(&kpu4_request_body_containing(&server, "kpu4 f3b turn 2"))
                        .unwrap();
                assert!(
                    body2_s.contains("sig_KPU4_F3B_T0_KEEP"),
                    "f3b turn 2 keeps T0: {body2_s}"
                );
                assert!(
                    !body2_s.contains("sig_KPU4_F3B_OWNER_NONE_CUT"),
                    "KPU4_F3B_OMIT_OWNER_NONE_T2: positional cut must omit owner-None block on turn 2: {body2_s}"
                );

                // Turn 3: latched -> still omitted.
                kpu4_restore_searchable_tools(&actor).await;
                kpu3_reset_counts();
                let t3 = run_native_history_prompt(&actor, "kpu4 f3b turn 3", "kpu4-f3b-3").await;
                kpu4_assert_ok(&t3, "f3b turn 3 sends");
                let body3_s =
                    serde_json::to_string(&kpu4_request_body_containing(&server, "kpu4 f3b turn 3"))
                        .unwrap();
                assert!(
                    !body3_s.contains("sig_KPU4_F3B_OWNER_NONE_CUT"),
                    "KPU4_F3B_OMIT_OWNER_NONE_T3: positional cut must omit owner-None block on turn 3: {body3_s}"
                );
            });
        });
    });
}

/// f4 (ruling 3 + ruling 8): a mid-turn sst flip refuses once without sending
/// or flipping mid-turn and leaves the latch unchanged; the next prompt sends
/// Inactive.
#[test]
fn kpu4_f4_mid_turn_config_change_refuses_once_no_flip() {
    use super::switch_projection::CLEAR_SST_BEFORE_BOUND_BUILD;
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive;
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("f4 next prompt"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                actor
                    .chat_state_handle
                    .push_user_messages_batch_and_ack(vec![
                        kpu3_server_discovery("f4-search"),
                        kpu4_server_result(),
                    ])
                    .await;
                kpu3_reset_counts();
                let refused = CLEAR_SST_BEFORE_BOUND_BUILD
                    .scope(
                        (),
                        run_native_history_prompt(&actor, "kpu4 f4 refused", "kpu4-f4-refused"),
                    )
                    .await;
                let error = refused.err().expect("mid-turn sst flip must refuse");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&error),
                    Some("native_history_build_refused"),
                    "{error}"
                );
                assert_eq!(kpu3_builds(), 0, "generation mismatch refuses before building");
                assert_eq!(kpu3_defects(), 0, "the changed binding never reaches admission");
                assert!(
                    server.requests().is_empty(),
                    "refused turn must send zero requests"
                );

                // Next prompt sees sst=false and sends Inactive cleanly.
                kpu3_reset_counts();
                let next =
                    run_native_history_prompt(&actor, "kpu4 f4 next", "kpu4-f4-next").await;
                kpu4_assert_ok(&next, "next prompt sends Inactive");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Inactive),
                    "next prompt stores Inactive"
                );
            });
        });
    });
}

#[derive(Clone)]
struct Kpu4ChildRunner {
    ctx: Arc<parking_lot::Mutex<Option<crate::agent::subagent::SubagentSpawnContext>>>,
    gateway: xai_acp_lib::AcpAgentGatewaySender,
}

impl xai_grok_tools::implementations::grok_build::task::coordinator::ChildRunner
    for Kpu4ChildRunner
{
    type Control = crate::agent::subagent::ShellChildRuntime;
    type RootControl =
        xai_grok_tools::implementations::grok_build::task::root_control::NoRootControl;
    type CompletionData = crate::agent::subagent::ShellCompletionData;
    type RunFuture = xai_grok_tools::implementations::grok_build::task::coordinator::LocalBoxFuture<
        xai_grok_tools::implementations::grok_build::task::coordinator::ChildRunOutput<
            crate::agent::subagent::ShellCompletionData,
        >,
    >;
    type ValidateFuture =
        xai_grok_tools::implementations::grok_build::task::coordinator::LocalBoxFuture<
            xai_grok_tools::implementations::grok_build::task::types::SubagentValidateTypeOutcome,
        >;
    type DescribeFuture =
        xai_grok_tools::implementations::grok_build::task::coordinator::LocalBoxFuture<
            xai_grok_tools::implementations::grok_build::task::types::SubagentDescribeOutcome,
        >;

    fn run(
        &self,
        run: xai_grok_tools::implementations::grok_build::task::coordinator::ChildRunRequest<
            Self::Control,
        >,
    ) -> Self::RunFuture {
        let ctx = self.ctx.lock().take().expect("kpu4 child ctx");
        let gateway = self.gateway.clone();
        Box::pin(async move {
            crate::agent::subagent::run_shell_child(
                run,
                ctx,
                crate::agent::subagent::ShellCompletionData::default(),
                gateway,
                None,
            )
            .await
        })
    }

    fn validate_type(&self, _: String, _: String) -> Self::ValidateFuture {
        Box::pin(std::future::ready(
            xai_grok_tools::implementations::grok_build::task::types::SubagentValidateTypeOutcome::Ok,
        ))
    }

    fn describe_type(&self, _: String, _: Option<String>, _: String) -> Self::DescribeFuture {
        Box::pin(std::future::ready(
            xai_grok_tools::implementations::grok_build::task::types::SubagentDescribeOutcome::Unavailable,
        ))
    }

    fn supports_wake(&self) -> bool {
        true
    }

    fn on_completed(
        &self,
        _completion: xai_grok_tools::implementations::grok_build::task::coordinator::ChildCompletion<
            Self::CompletionData,
        >,
        terminal_published: Box<dyn FnOnce() + Send>,
    ) {
        terminal_published();
    }
}

/// f5 (ruling 9): a verbatim fork child spawned through `run_shell_child`
/// inherits its parent's session form latch and runs its first turn Inactive
/// (D2 bytes), never re-sending parent's D2-sent Discovery raw.
/// Kills `m02-fresh-child-latch`.
#[test]
fn kpu4_f5_verbatim_fork_child_inherits_the_latch() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive;
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };
    use xai_grok_tools::implementations::grok_build::task::types::{
        SubagentOwner, SubagentRequest,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    messages_discovery_pair_sse("f5 seed search"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("f5 parent inactive"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("f5 child reply"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                kpu4_configure_messages_row(&actor, &server, "test").await;
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::system(
                        "f5 parent system prompt",
                    ))
                    .await;

                // Seed turn: real Selected search creates server-kind Discovery pair.
                let seed =
                    run_native_history_prompt(&actor, "kpu4 f5 seed", "kpu4-f5-seed").await;
                kpu4_assert_ok(&seed, "f5 seed sends");

                // Parent turn 1: bridge-only -> Inactive over Discovery -> sets parent's latch!
                kpu3_bridge_only(&actor).await;
                kpu3_reset_counts();
                let parent_t1 =
                    run_native_history_prompt(&actor, "kpu4 f5 parent turn 1", "kpu4-f5-parent")
                        .await;
                kpu4_assert_ok(&parent_t1, "parent turn 1 sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Inactive),
                    "parent turn 1 must be Inactive"
                );

                // Spawn a Selected-capable verbatim fork child through `run_shell_child`.
                let workdir = tempfile::tempdir().expect("child workdir");
                let mut child_ctx = crate::test_support::lsp_runtime::ctx_with_toggle(
                    std::collections::HashMap::new(),
                );
                child_ctx.parent_cwd = workdir.path().to_path_buf();
                child_ctx.parent_session_id = actor.session_info.id.0.to_string();
                child_ctx.parent_chat_state = Some(actor.chat_state_handle.clone());
                child_ctx.model_id = acp::ModelId::new("test");
                // The child inherits the same session-local API-key scope.
                child_ctx.sampling_config = actor.reconstruct_full_config().await;
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                let mut models = indexmap::IndexMap::new();
                models.insert("test".to_owned(), entry);
                child_ctx.models_manager = crate::agent::remote_config::ModelsManager::new(
                    None,
                    models,
                    acp::ModelId::new("test"),
                    child_ctx.auth_manager.clone(),
                    crate::agent::config::Config::default(),
                );
                child_ctx.fs = Arc::new(xai_grok_workspace::file_system::LocalFs::new(
                    workdir.path().to_path_buf(),
                ));
                let (parent_cmd_tx, mut parent_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                child_ctx.parent_cmd_tx = Some(parent_cmd_tx);
                let parent_usage_ack = tokio::task::spawn_local(async move {
                    while let Some(cmd) = parent_cmd_rx.recv().await {
                        if let crate::session::SessionCommand::RecordSubagentUsage {
                            respond_to, ..
                        } = cmd
                        {
                            let _ = respond_to.send(());
                        }
                    }
                });
                child_ctx.parent_native_form_latch = Some(*actor.native_form_latch.lock());

                let (gw_tx, _gw_rx) = tokio::sync::mpsc::unbounded_channel();
                let gateway = xai_acp_lib::AcpAgentGatewaySender::new(gw_tx);
                let (command_tx, command_rx) = SubagentCoordinator::<Kpu4ChildRunner>::channel();
                let coordinator = tokio::task::spawn_local(
                    SubagentCoordinator::from_channel(
                        command_rx,
                        Kpu4ChildRunner {
                            ctx: Arc::new(parking_lot::Mutex::new(Some(child_ctx))),
                            gateway,
                        },
                        CoordinatorConfig::default(),
                    )
                    .run(),
                );
                let backend = ChannelBackend::for_coordinator_session(
                    command_tx,
                    actor.session_info.id.0.as_ref(),
                );
                let request = SubagentRequest {
                    id: uuid::Uuid::now_v7().to_string(),
                    prompt: "kpu4 f5 child prompt".into(),
                    description: "f5 verbatim fork child".into(),
                    subagent_type: "general-purpose".into(),
                    parent_session_id: actor.session_info.id.0.to_string(),
                    parent_prompt_id: None,
                    resume_from: None,
                    cwd: None,
                    runtime_overrides: Default::default(),
                    run_in_background: false,
                    surface_completion: false,
                    await_to_completion: true,
                    fork_context: true,
                    context: Default::default(),
                    owner: SubagentOwner::Task,
                    cancel_token: tokio_util::sync::CancellationToken::new(),
                    spawn_root: Default::default(),
                    tool_call_id: None,
                };
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    backend.spawn(request, None),
                )
                .await
                .expect("f5 child spawn timed out")
                .expect("f5 child spawn rpc");
                drop(backend);
                let _ = coordinator.await;
                parent_usage_ack.abort();
                assert!(
                    result.success,
                    "KPU4_F5_CHILD_INHERITS_LATCH: f5 child run must succeed as Inactive (got error: {:?})",
                    result.error
                );
                let child_body = kpu4_request_body_containing(&server, "kpu4 f5 child prompt");
                assert!(
                    !kpu4_has_raw_server_tool_use(&child_body),
                    "KPU4_F5_CHILD_INHERITS_LATCH: verbatim fork child of latched parent must run Inactive (D2), not raw: {child_body}"
                );
            });
        });
    });
}

/// f6 (ruling 10): a fork child whose inherited prefix holds D2-sent Discovery
/// keeps the latch across a compaction that re-pins the prefix, and clears the
/// latch once pressure forces compaction to release the prefix.
/// Kills `clearIgnoresPrefix`.
#[test]
fn kpu4_f6_fork_child_compaction_keeps_latch_until_prefix_released() {
    use std::sync::atomic::Ordering;
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
        Inactive, Selected,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                let filler = "x".repeat(4_000);
                let mut prefix = vec![
                    ConversationItem::system("f6 fork child system"),
                    ConversationItem::user(format!("f6 inherited user {filler}")),
                    kpu3_server_discovery("f6-inherited-search"),
                    kpu4_server_result(),
                    ConversationItem::assistant(format!("f6 inherited answer {filler}")),
                ];
                for i in 0..4 {
                    prefix.push(ConversationItem::user(format!("f6 pad u{i} {filler}")));
                    prefix.push(ConversationItem::assistant(format!("f6 pad a{i} {filler}")));
                }
                let prefix_len = prefix.len();
                // Build a disk-backed fork child session via summary.inherited_prefix_len
                // so both Inactive and Selected (post-release) turns have real persistence.
                let dir = tempfile::tempdir().expect("f6 dir");
                let info = crate::session::info::Info {
                    id: acp::SessionId::new("kpu4-f6-fork-child"),
                    cwd: "/tmp".into(),
                };
                let adapter =
                    crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                        dir.path().to_path_buf(),
                    );
                let mut summary =
                    crate::session::persistence::Summary::new(&info, acp::ModelId::new("test"))
                        .expect("f6 summary");
                summary.inherited_prefix_len = Some(prefix_len);
                summary.native_form_latch = Some(crate::session::persistence::NativeFormLatch {
                    d2_sent_since_cut: true,
                    thinking_cut_after_item: None,
                });
                std::fs::write(
                    dir.path().join("summary.json"),
                    serde_json::to_vec_pretty(&summary).unwrap(),
                )
                .expect("write f6 summary");
                use crate::session::storage::StorageAdapter;
                adapter
                    .replace_chat_history(&info, &prefix)
                    .await
                    .expect("write f6 prefix history");

                let session = NativeHistorySession::open(
                    &server,
                    0,
                    NativeAckPolicy::Pass,
                    Some((dir, info)),
                )
                .await;
                let actor = session.actor.clone();
                actor.compaction.threshold_percent.set(80);
                kpu4_restore_searchable_tools(&actor).await;
                kpu4_configure_messages_row(&actor, &server, "test").await;
                {
                    let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
                    cfg.context_window = std::num::NonZeroU64::new(200_000).unwrap();
                    actor.chat_state_handle.update_sampling_config(cfg);
                    let _ = actor.chat_state_handle.get_sampling_config().await;
                }

                // Latch is inherited (and also exercised via an Inactive turn).
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("f6 init inactive"),
                );
                kpu3_reset_counts();
                let init =
                    run_native_history_prompt(&actor, "kpu4 f6 init", "kpu4-f6-init").await;
                kpu4_assert_ok(&init, "f6 init sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Inactive)
                );

                // Step 1: compact with a generous context window so preserve_inherited_prefix
                // re-pins the inherited prefix (including the D2-sent Discovery).
                kpu4_run_compact_ok(&actor, &server).await;
                assert!(
                    !actor.compaction.prefix_released.load(Ordering::Relaxed),
                    "step 1 must keep the inherited prefix pinned"
                );
                assert!(
                    actor
                        .chat_state_handle
                        .get_conversation()
                        .await
                        .iter()
                        .any(|i| matches!(i, ConversationItem::Discovery { .. })),
                    "step 1 installed history still holds inherited Discovery"
                );
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(vec![
                        json!({"type":"message_start","message":{
                            "id":"msg_f6_repin","type":"message","role":"assistant","model":"test",
                            "content":[],"stop_reason":null,"usage":{"input_tokens":20000,"output_tokens":0}
                        }}),
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"f6 after repin"}}),
                        json!({"type":"content_block_stop","index":0}),
                        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{
                            "input_tokens":20000,"output_tokens":8
                        }}),
                        json!({"type":"message_stop"}),
                    ]),
                );
                kpu3_reset_counts();
                let after_repin =
                    run_native_history_prompt(&actor, "kpu4 f6 after repin", "kpu4-f6-repin").await;
                kpu4_assert_ok(&after_repin, "f6 after repin sends");
                let mode_repin = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(
                    mode_repin,
                    Some(Inactive),
                    "KPU4_F6_KEEP_LATCH_ON_REPIN: latch must stay set while inherited D2 Discovery survives"
                );
                let repin_body = kpu4_request_body_containing(&server, "kpu4 f6 after repin");
                assert!(
                    !kpu4_has_raw_server_tool_use(&repin_body),
                    "f6 after repin must emit D2: {repin_body}"
                );

                // Step 2: lower context_window below the pinned prefix size (20k reported
                // tokens vs 15k window at 80% threshold = 12k) so compaction releases the
                // prefix under pressure and drops Discovery.
                {
                    let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
                    cfg.context_window = std::num::NonZeroU64::new(15_000).unwrap();
                    actor.chat_state_handle.update_sampling_config(cfg);
                    let _ = actor.chat_state_handle.get_sampling_config().await;
                }
                kpu4_run_compact_ok(&actor, &server).await;
                assert!(
                    actor.compaction.prefix_released.load(Ordering::Relaxed),
                    "step 2 must release the inherited prefix under pressure"
                );
                assert!(
                    !actor
                        .chat_state_handle
                        .get_conversation()
                        .await
                        .iter()
                        .any(|i| matches!(i, ConversationItem::Discovery { .. })),
                    "step 2 installed history must contain 0 Discovery items"
                );

                // Restore generous window and verify the next turn re-enters Selected!
                {
                    let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
                    cfg.context_window = std::num::NonZeroU64::new(200_000).unwrap();
                    actor.chat_state_handle.update_sampling_config(cfg);
                    let _ = actor.chat_state_handle.get_sampling_config().await;
                }
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("f6 after release"),
                );
                kpu3_reset_counts();
                let after_release = run_native_history_prompt(
                    &actor,
                    "kpu4 f6 after release",
                    "kpu4-f6-release",
                )
                .await;
                kpu4_assert_ok(&after_release, "f6 after release sends");
                let mode_release = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(
                    mode_release,
                    Some(Selected),
                    "KPU4_F6_CLEAR_ON_RELEASE: releasing prefix and dropping Discovery must clear latch to Selected"
                );
            });
        });
    });
}

/// SC (HANDOFF-formal.md:134): side calls (`prepare_side_call` / `parent_cached_request`)
/// must never set the session form latch.
#[test]
fn kpu4_side_call_does_not_set_form_latch() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected;
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    messages_discovery_pair_sse("sc seed search"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("sc t1"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("sc t2"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::system("sc system prompt"))
                    .await;

                // Seed turn: real Selected search creates server-kind Discovery pair.
                let seed =
                    run_native_history_prompt(&actor, "kpu4 sc seed", "kpu4-sc-seed").await;
                kpu4_assert_ok(&seed, "sc seed sends");

                // Turn 1: Selected.
                kpu3_reset_counts();
                let t1 = run_native_history_prompt(&actor, "kpu4 sc turn 1", "kpu4-sc-1").await;
                kpu4_assert_ok(&t1, "sc turn 1 sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Selected)
                );

                // Side call over the same Discovery history (runs Inactive).
                let setup = actor.prepare_side_call().await.expect("sc side-call setup");
                let tools = actor.prepare_side_call_tool_specs(&setup.binding).await;
                let _req = actor.parent_cached_request(super::side_call::AuxCall {
                    items: actor.chat_state_handle.get_conversation().await,
                    tools,
                    hosted_tools: Vec::new(),
                    config: setup.binding.config.clone(),
                    latch: *actor.native_form_latch.lock(),
                    conv_id: "kpu4-sc-aux".into(),
                    req_id: "kpu4-sc-aux-req".into(),
                });

                // Turn 2: must STILL be Selected (side call did not latch the session).
                kpu3_reset_counts();
                let t2 = run_native_history_prompt(&actor, "kpu4 sc turn 2", "kpu4-sc-2").await;
                kpu4_assert_ok(&t2, "sc turn 2 sends");
                assert_eq!(
                    super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                        .with(|log| log.borrow().last().map(|row| row.requirement)),
                    Some(Selected),
                    "KPU4_SC_NO_LATCH: side call must not set session form latch"
                );
                let body2 = kpu4_request_body_containing(&server, "kpu4 sc turn 2");
                assert!(
                    kpu4_has_raw_server_tool_use(&body2),
                    "sc turn 2 must stay raw Selected: {body2}"
                );
            });
        });
    });
}
