use crate::session::persistence::{ExplicitSessionOpen, PersistenceMsg};
use serde_json::{Value, json};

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
            let directory = tempfile::tempdir().unwrap();
            let info = crate::session::info::Info {
                id: agent_client_protocol::SessionId::new("route"),
                cwd: "/tmp".into(),
            };
            let persistence = crate::session::persistence::new_with_explicit_dir(
                &info,
                directory.path().to_owned(),
                crate::session::persistence::default_model_id(),
                xai_grok_sampler::SamplingClient::new(xai_grok_sampler::SamplerConfig::default())
                    .unwrap(),
                "test".into(),
                ExplicitSessionOpen::New {
                    identity: None,
                    next_trace_turn: None,
                },
            )
            .await
            .unwrap();
            let actor = super::length_salvage_tests::test_actor_with_persistence(
                &server,
                0,
                256_000,
                xai_grok_sampling_types::ApiBackend::Messages,
                false,
                persistence.tx.clone(),
            )
            .await;
            let mut entry = super::support::entry_with_search_flag("test", true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            actor.models_manager.insert_test_entry("test", entry);
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.supports_search_tool = true;
            sampling.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
            sampling.responses_dialect =
                Some(xai_grok_sampling_types::ResponsesReplayDialect::Codex);
            actor.chat_state_handle.update_sampling_config(sampling);
            let _ = actor.chat_state_handle.get_sampling_config().await;

            super::length_salvage_tests::run_prompt(&actor, "smr-1")
                .await
                .expect("primary send");
            let (respond_to, ack) = tokio::sync::oneshot::channel();
            persistence
                .tx
                .send(PersistenceMsg::FlushAndAck { respond_to })
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), ack)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let view = crate::session::SessionTranscriptReader::open(directory.path()).unwrap();
            let summary: Value = serde_json::to_value(view.summary().unwrap()).unwrap();
            assert_eq!(
                summary.get("search_route"),
                Some(&json!({"tool_search_mode": "server", "responses_dialect": "codex"})),
                "SMR_SEND_TIME: the primary send must record its search route: {summary}"
            );
            assert!(summary.get("tool_search_mode").is_none());
        });
    });
}
