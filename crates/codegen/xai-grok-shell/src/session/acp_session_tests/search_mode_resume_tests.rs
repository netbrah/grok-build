// search-mode-resume (harness-lead ruling 2026-12-14): the primary send records the
// tool-search mode and dialect it went out with, nested under summary.json
// `search_route` next to the agent selection.

#[test]
fn smr_primary_send_persists_the_search_route_it_was_sent_with() {
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("smr turn 1"),
            );
            let session = stale_history_session(&server).await;
            let actor = session.actor.clone();
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
            sampling.responses_dialect =
                Some(xai_grok_sampling_types::ResponsesReplayDialect::Codex);
            actor.chat_state_handle.update_sampling_config(sampling);
            let _ = actor.chat_state_handle.get_sampling_config().await;

            let turn = run_native_history_prompt(&actor, "smr turn 1", "smr-1").await;
            kpu4_assert_ok(&turn, "smr turn 1 sends");
            kpu4_flush_persistence(&session).await;

            let summary: Value = serde_json::from_slice(
                &std::fs::read(session.directory.path().join("summary.json"))
                    .expect("summary.json"),
            )
            .expect("summary json");
            assert_eq!(
                summary.get("search_route"),
                Some(&json!({"tool_search_mode": "server", "responses_dialect": "codex"})),
                "SMR_SEND_TIME: the primary send must record its search route: {summary}"
            );
            assert!(summary.get("tool_search_mode").is_none());
        });
    });
}
