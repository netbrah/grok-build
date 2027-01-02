use super::support::*;
use super::*;
use serde_json::{Value, json};
use xai_grok_test_support::{MockInferenceServer, ScriptedResponse, SseEvent};

const NATIVE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum NativeAckPolicy {
    Pass,
    WriteFailure,
    LoseReply,
    HoldReply,
}

struct NativeHistorySession {
    actor: Arc<SessionActor>,
    persistence: crate::session::persistence::PersistenceHandle,
    directory: tempfile::TempDir,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _models: tempfile::TempDir,
    observed: Arc<std::sync::Mutex<Vec<xai_grok_sampler::SamplingEvent>>>,
    observed_changed: Arc<tokio::sync::Notify>,
    native_end_processed: Arc<tokio::sync::Notify>,
    native_ended: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for NativeHistorySession {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl NativeHistorySession {
    async fn new(server: &MockInferenceServer) -> Self {
        Self::with_options(server, 0, NativeAckPolicy::Pass).await
    }
    async fn new_with_chat_events(
        server: &MockInferenceServer,
    ) -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<xai_chat_state::ChatStateEvent>,
    ) {
        let (session, rx) =
            Self::open_with_events(server, 0, NativeAckPolicy::Pass, None, true).await;
        (session, rx.expect("chat event receiver requested"))
    }
    async fn with_retries(server: &MockInferenceServer, max_attempts: u32) -> Self {
        Self::with_options(server, max_attempts, NativeAckPolicy::Pass).await
    }
    async fn with_ack_policy(server: &MockInferenceServer, policy: NativeAckPolicy) -> Self {
        Self::with_options(server, 0, policy).await
    }
    async fn with_options(
        server: &MockInferenceServer,
        max_attempts: u32,
        policy: NativeAckPolicy,
    ) -> Self {
        Self::open(server, max_attempts, policy, None).await
    }
    /// Reopen the session `previous` wrote the way a resumed session does: a `Wake` open of the
    /// same directory and a chat state rebuilt from the history loaded from disk.
    async fn resume(server: &MockInferenceServer, mut previous: NativeHistorySession) -> Self {
        let info = previous.actor.session_info.clone();
        let directory = std::mem::replace(&mut previous.directory, tempfile::tempdir().unwrap());
        for task in previous.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
        drop(previous);
        tokio::task::yield_now().await;
        Self::open(server, 0, NativeAckPolicy::Pass, Some((directory, info))).await
    }
    async fn open(
        server: &MockInferenceServer,
        max_attempts: u32,
        policy: NativeAckPolicy,
        resume: Option<(tempfile::TempDir, crate::session::info::Info)>,
    ) -> Self {
        Self::open_with_events(server, max_attempts, policy, resume, false)
            .await
            .0
    }
    async fn open_with_events(
        server: &MockInferenceServer,
        max_attempts: u32,
        policy: NativeAckPolicy,
        resume: Option<(tempfile::TempDir, crate::session::info::Info)>,
        capture_chat_events: bool,
    ) -> (
        Self,
        Option<tokio::sync::mpsc::UnboundedReceiver<xai_chat_state::ChatStateEvent>>,
    ) {
        let resumed = resume.is_some();
        let (directory, resumed_info) = match resume {
            Some((directory, info)) => (directory, Some(info)),
            None => (tempfile::tempdir().unwrap(), None),
        };
        let config = xai_grok_sampler::SamplerConfig {
            base_url: server.url(),
            model: "test".into(),
            api_key: Some("test-key".into()),
            api_backend: xai_grok_sampler::ApiBackend::Messages,
            max_completion_tokens: Some(4096),
            max_retries: Some(max_attempts),
            ..Default::default()
        };
        let mut info = resumed_info.unwrap_or_else(|| crate::session::info::Info {
            id: acp::SessionId::new(format!(
                "native-history-{}",
                directory.path().file_name().unwrap().to_string_lossy()
            )),
            cwd: "/tmp".into(),
        });
        let (history, resumed_latch, resumed_prefix_len) = if resumed {
            use crate::session::storage::StorageAdapter;
            let loaded = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                directory.path().to_path_buf(),
            )
            .load_session(&info)
            .await
            .unwrap();
            let latch = crate::session::persistence::NativeFormLatch::resolve_initial(
                loaded.summary.native_form_latch,
                &loaded.chat_history,
            );
            (loaded.chat_history, latch, loaded.summary.inherited_prefix_len)
        } else {
            (Vec::new(), Default::default(), None)
        };
        if let Some(fixture_info) = selected_self_reference_tests::fixture_info() {
            info = fixture_info;
        }
        let persistence = crate::session::persistence::new_with_explicit_dir(
            &info,
            directory.path().to_path_buf(),
            acp::ModelId::new("test"),
            xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
            "test".into(),
            if resumed {
                crate::session::persistence::ExplicitSessionOpen::Wake
            } else {
                crate::session::persistence::ExplicitSessionOpen::New {
                    identity: None,
                    next_trace_turn: None,
                }
            },
        )
        .await
        .unwrap();
        let mut tasks = Vec::new();
        let chat_tx = if matches!(
            policy,
            NativeAckPolicy::LoseReply | NativeAckPolicy::HoldReply
        ) {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            let real = persistence.tx.clone();
            tasks.push(tokio::task::spawn_local(async move {
                while let Some(message) = rx.recv().await {
                    match message {
                        PersistenceMsg::PersistNativeGenerationAndAck { write, respond_to } => {
                            let (disk_tx, disk_rx) = tokio::sync::oneshot::channel();
                            real.send(PersistenceMsg::PersistNativeGenerationAndAck {
                                write,
                                respond_to: disk_tx,
                            })
                            .unwrap();
                            let actual = disk_rx.await.unwrap();
                            assert!(
                                actual.is_ok(),
                                "the real adapter must finish before injecting lost ACK"
                            );
                            if matches!(policy, NativeAckPolicy::HoldReply) {
                                let _held_reply = respond_to;
                                std::future::pending::<()>().await;
                            } else {
                                drop(respond_to);
                            }
                        }
                        message => {
                            real.send(message).unwrap();
                        }
                    }
                }
            }));
            tx
        } else {
            persistence.tx.clone()
        };
        let resumed_chat_tx = chat_tx.clone();
        let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        let gateway_task = tokio::task::spawn_local(async move {
            while let Some(message) = gateway_rx.recv().await {
                if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                    let _ = args.response_tx.send(Ok(()));
                }
            }
        });
        let (mut actor, _) = create_test_actor_with_chat_persistence(
            0,
            256_000,
            85,
            gateway_tx,
            persistence.tx.clone(),
            Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(chat_tx)),
        )
        .await;
        let chat_event_rx = if resumed || capture_chat_events {
            let config = actor.chat_state_handle.get_sampling_config().await.unwrap();
            let (events, events_rx) = tokio::sync::mpsc::unbounded_channel();
            actor.chat_state_handle = xai_chat_state::ChatStateActor::spawn(
                history,
                config,
                Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                    resumed_chat_tx,
                )),
                events,
                tokio_util::sync::CancellationToken::new(),
            );
            Some(events_rx)
        } else {
            None
        };
        actor.session_info = info;
        *actor.native_form_latch.lock() = resumed_latch;
        if resumed_prefix_len.is_some() {
            actor.startup_hints.inherited_prefix_len = resumed_prefix_len;
        }
        actor.max_retries = max_attempts;
        // These fixtures declare sampler attempts, not turn-level recovery attempts.
        actor.transient_retry_enabled = false;
        actor.memory.flush_config.enabled = false;
        actor.memory.dream_config.enabled = false;
        actor.memory.save_on_end = false;
        let (manager, models) = manager_with_entries();
        let mut entry = entry_with_search_flag("test", false);
        entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
        entry.api_base_url = Some(server.url());
        entry.api_key = Some("test-key".into());
        manager.insert_test_entry("test", entry);
        manager.set_current_model_id(acp::ModelId::new("test"));
        actor.models_manager = manager;
        let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
        sampling.base_url = server.url();
        sampling.model = "test".into();
        sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
        sampling.max_completion_tokens = Some(4096);
        sampling.max_retries = Some(max_attempts);
        actor.chat_state_handle.update_sampling_config(sampling);
        let mut credentials = actor.chat_state_handle.get_credentials().await;
        credentials.api_key = Some("test-key".into());
        actor.chat_state_handle.update_credentials(credentials);
        let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
        actor.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
            config,
            xai_grok_sampler::RetryPolicy {
                max_retries: max_attempts,
                ..Default::default()
            },
            sampler_tx,
        );
        let actor = Arc::new(actor);
        let drainer = actor.clone();
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = observed.clone();
        let observed_changed = Arc::new(tokio::sync::Notify::new());
        let changed = observed_changed.clone();
        let native_end_processed = Arc::new(tokio::sync::Notify::new());
        let end_processed = native_end_processed.clone();
        let native_ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ended = native_ended.clone();
        let sampler_task = tokio::task::spawn_local(async move {
            while let Some(event) = sampler_rx.recv().await {
                let end = matches!(&event, xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                    evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::End, ..
                });
                recorded.lock().unwrap().push(event.clone());
                changed.notify_one();
                drainer.handle_sampling_event(event).await;
                if end {
                    ended.store(true, std::sync::atomic::Ordering::SeqCst);
                    end_processed.notify_one();
                }
            }
        });
        (
            Self {
                actor,
                persistence,
                directory,
                tasks: {
                    tasks.extend([gateway_task, sampler_task]);
                    tasks
                },
                _models: models,
                observed,
                observed_changed,
                native_end_processed,
                native_ended,
            },
            chat_event_rx,
        )
    }

    async fn sample_outcome(&self) -> Result<SamplerTurnOutcome, acp::Error> {
        self.actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user("find the account"))
            .await;
        let (mut request, binding) = self
            .actor
            .chat_state_handle
            .build_request_with_binding(
                u8_with_entry(xai_chat_state::NativeToolCandidates::builtins_only(
                    Vec::new(),
                )),
                None,
                false,
                None,
                self.actor.session_id_string(),
                "native-history-observer".into(),
            )
            .await
            .unwrap();
        request.x_grok_turn_idx = Some(self.actor.current_turn_number.get().to_string());
        let mut budget = self.actor.rate_limit_wait_budget(None);
        self.actor
            .run_turn_via_sampler(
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
    }

    async fn sample(&self) {
        let outcome = self.sample_outcome().await.unwrap();
        let SamplerTurnOutcome::Response(response, metrics) = outcome else {
            panic!("expected the real accepted Messages response");
        };
        self.actor
            .record_response_token_usage(&response, Some(metrics.time_to_last_byte_ms));
        self.actor
            .record_response_items(response.items, response.usage.is_some())
            .await;
        self.actor.chat_state_handle.get_conversation().await;
        let (respond_to, ack) = tokio::sync::oneshot::channel();
        self.persistence
            .tx
            .send(PersistenceMsg::FlushAndAck { respond_to })
            .unwrap();
        tokio::time::timeout(NATIVE_TIMEOUT, ack)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

fn native_history_frames() -> Vec<Value> {
    vec![
        json!({"type":"message_start","message":{
            "id":"msg_native_history","type":"message","role":"assistant","model":"test",
            "content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0,
                "cache_read_input_tokens":4,"cache_creation_input_tokens":0,
                "cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0}}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"before"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"step"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":" by step"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"signed"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{
            "type":"server_tool_use","id":"srvtoolu_native_history","name":"tool_search_tool_regex","input":{}}
        }),
        json!({"type":"content_block_delta","index":2,"delta":{
            "type":"input_json_delta","partial_json":"{\"query\":\"account\"}"}
        }),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"content_block_start","index":3,"content_block":{
            "type":"tool_search_tool_result","tool_use_id":"srvtoolu_native_history",
            "content":{"type":"tool_search_tool_search_result","tool_references":[
                {"type":"tool_reference","tool_name":"read_file"}]}}
        }),
        json!({"type":"content_block_stop","index":3}),
        json!({"type":"content_block_start","index":4,"content_block":{"type":"text","text":"after"}}),
        json!({"type":"content_block_stop","index":4}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{
            "input_tokens":11,"output_tokens":7,"thinking_tokens":2,"cache_read_input_tokens":4}}
        ),
        json!({"type":"message_stop"}),
    ]
}

fn native_history_script(frames: Vec<Value>) -> ScriptedResponse {
    ScriptedResponse::sse(
        frames
            .into_iter()
            .map(|frame| SseEvent::data(frame.to_string()))
            .collect(),
    )
}

fn native_blob(directory: &std::path::Path, reference: &Value) -> Value {
    use sha2::{Digest, Sha256};
    let digest = reference["digest"].as_str().expect("native blob digest");
    assert_eq!(digest.len(), 64);
    assert!(
        digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    let bytes = std::fs::read(
        directory
            .join("native_history/blobs")
            .join(format!("{digest}.json")),
    )
    .unwrap();
    assert_eq!(bytes.len() as u64, reference["byte_len"].as_u64().unwrap());
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), digest);
    assert!(!bytes.ends_with(b"\n"));
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn persisted_versioned_native_record() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::session::storage::StorageAdapter;
            let ordinary = native_untracked_output(native_history_frames()).await;
            let server = MockInferenceServer::start().await.unwrap();
            server.enqueue_response(
                "/v1/messages",
                native_history_script(native_history_frames()),
            );
            let session = NativeHistorySession::new(&server).await;
            let outcome = tokio::time::timeout(NATIVE_TIMEOUT, session.sample_outcome())
                .await
                .unwrap();
            let captured_output =
                if let Ok(SamplerTurnOutcome::Response(response, metrics)) = outcome {
                    let output = native_response_observation(&response);
                    assert_eq!(
                        output, ordinary,
                        "R10 F4: capture leaves the ordinary output and usage unchanged"
                    );
                    session
                        .actor
                        .record_response_token_usage(&response, Some(metrics.time_to_last_byte_ms));
                    session
                        .actor
                        .record_response_items(response.items, response.usage.is_some())
                        .await;
                    Some(output)
                } else {
                    None
                };
            session.actor.chat_state_handle.get_conversation().await;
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
            assert_eq!(server.messages_request_count(), 1);
            let info = crate::session::info::Info {
                id: session.actor.session_info.id.clone(),
                cwd: session.actor.session_info.cwd.clone(),
            };
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                session.directory.path().to_path_buf(),
            );
            let loaded = adapter.load_session(&info).await.unwrap();
            let light = adapter.load_session_without_updates(&info).await.unwrap();
            assert_eq!(
                serde_json::to_value(loaded.chat_history).unwrap(),
                serde_json::to_value(light.chat_history).unwrap()
            );
            let bytes = std::fs::read(session.directory.path().join("native_history/current.json"))
                .unwrap_or_default();
            let record: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            assert_eq!(
                record["schema_version"], 3,
                "W00: real decode -> actor -> disk must retain NativeSearchHistoryV1"
            );
            assert_eq!(
                captured_output,
                Some(ordinary),
                "R10 F4: captured completion equals the ordinary typed control"
            );
            assert_eq!(record["policy_revision"], 1);
            assert_eq!(record["reader_floor"], 3);
            assert_eq!(record["limits_revision"], 2);
            let source = native_blob(session.directory.path(), &record["source"]);
            let active = native_blob(session.directory.path(), &record["active"]);
            let ledger = native_blob(session.directory.path(), &record["ledger"]);
            assert_eq!(source["responses"].as_array().unwrap().len(), 1);
            assert_eq!(source["responses"][0]["status"], "Accepted");
            assert_eq!(source["responses"][0]["stream_complete"], true);
            assert_eq!(
                source["responses"][0]["provider_response_id"],
                "msg_native_history"
            );
            let blocks = source["ordered_blocks"].as_array().unwrap();
            assert_eq!(blocks.len(), 5);
            let raw: Vec<Value> = blocks
                .iter()
                .enumerate()
                .map(|(index, block)| {
                    assert_eq!(block["wire_index"], index);
                    assert_eq!(block["arrival_ordinal"], index);
                    assert_eq!(block["state"], "ClosedFaithful");
                    native_blob(session.directory.path(), &block["block"])
                })
                .collect();
            assert_eq!(raw[0], json!({"type":"text","text":"before"}));
            assert_eq!(
                raw[1],
                json!({"type":"thinking","thinking":"step by step","signature":"signed"})
            );
            assert_eq!(raw[2]["input"], json!({"query":"account"}));
            assert_eq!(raw[3]["tool_use_id"], "srvtoolu_native_history");
            assert!(raw[3].get("id").is_none());
            assert_eq!(raw[4], json!({"type":"text","text":"after"}));
            assert_eq!(active["view_links"].as_array().unwrap().len(), 5);
            assert_eq!(ledger["usage"][0]["observed"]["input_tokens"], 11);
            assert_eq!(ledger["usage"][0]["observed"]["output_tokens"], 7);
            assert_eq!(ledger["usage"][0]["observed"]["thinking_tokens"], 2);
            assert_eq!(
                ledger["usage"][0]["observed"]["cache_creation_input_tokens"],
                0
            );
            assert_eq!(ledger["usage"][0]["http_dispatches"], 1);
            assert!(source["eligible_snapshots"].as_array().unwrap().is_empty());
            assert_eq!(
                source["producing_bindings"][0]["origin"]["status"],
                "Unknown"
            );
            native_history_live_ledger_reload().await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn native_history_failed_attempt_survives_disk_reload() {
    let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::session::storage::StorageAdapter;
            let mut disk_observations = Vec::new();
            for upstream_error in [true, false] {
                let server = MockInferenceServer::start().await.unwrap();
                let mut frames = native_history_frames()[..10].to_vec();
                if upstream_error {
                    frames.push(json!({"type":"error","error":{
                        "type":"invalid_request_error","message":"native fixture stream failed"}
                    }));
                }
                server.enqueue_response("/v1/messages", native_history_script(frames));
                let session = NativeHistorySession::new(&server).await;
                let outcome = tokio::time::timeout(NATIVE_TIMEOUT, session.sample_outcome())
                    .await
                    .unwrap();
                assert!(
                    outcome.is_err(),
                    "failed attempt must not become an accepted response"
                );
                let observations = session.observed.lock().unwrap();
                let failures: Vec<_> = observations
                    .iter()
                    .filter_map(|event| match event {
                        xai_grok_sampler::SamplingEvent::Failed { error, .. } => Some(error),
                        _ => None,
                    })
                    .collect();
                assert_eq!(failures.len(), 1);
                assert!(!observations.iter().any(|event| matches!(
                    event,
                    xai_grok_sampler::SamplingEvent::Completed { .. }
                )));
                let expected = xai_grok_sampling_types::SamplingError::StreamError {
                    error_type: if upstream_error {
                        "invalid_request_error"
                    } else {
                        "stream_truncated"
                    }
                    .into(),
                    message: if upstream_error {
                        "native fixture stream failed"
                    } else {
                        "stream ended without done (no message_stop)"
                    }
                    .into(),
                    code: None,
                };
                let expected = if upstream_error {
                    expected
                } else {
                    let info = xai_grok_sampler::SamplingErrorInfo::from(&expected);
                    xai_grok_sampling_types::SamplingError::Api {
                        status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                        message: info.message,
                        model_metadata: info.model_metadata,
                        retry_after_secs: info.retry_after_secs,
                        should_retry: info.should_retry,
                        error_code: info.error_code,
                    }
                };
                assert_eq!(
                    serde_json::to_value(failures[0]).unwrap(),
                    serde_json::to_value(xai_grok_sampler::SamplingErrorInfo::from(&expected))
                        .unwrap(),
                    "native observation must preserve the original rich terminal"
                );
                drop(observations);
                assert_eq!(server.messages_request_count(), 1);
                session.actor.chat_state_handle.get_conversation().await;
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
                let info = crate::session::info::Info {
                    id: session.actor.session_info.id.clone(),
                    cwd: session.actor.session_info.cwd.clone(),
                };
                let adapter =
                    crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                        session.directory.path().to_path_buf(),
                    );
                let loaded = adapter.load_session(&info).await.unwrap();
                let light = adapter.load_session_without_updates(&info).await.unwrap();
                assert_eq!(
                    serde_json::to_value(loaded.chat_history).unwrap(),
                    serde_json::to_value(light.chat_history).unwrap()
                );
                let bytes =
                    std::fs::read(session.directory.path().join("native_history/current.json"))
                        .unwrap_or_default();
                let record: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let source = if record.is_object() {
                    native_blob(session.directory.path(), &record["source"])
                } else {
                    Value::Null
                };
                let ledger = if record.is_object() {
                    native_blob(session.directory.path(), &record["ledger"])
                } else {
                    Value::Null
                };
                let partial = source
                    .get("ordered_blocks")
                    .and_then(Value::as_array)
                    .and_then(|blocks| blocks.get(2))
                    .and_then(|block| block.get("partial"))
                    .filter(|reference| reference.is_object())
                    .map(|reference| native_blob(session.directory.path(), reference))
                    .unwrap_or(Value::Null);
                disk_observations.push((record, source, ledger, partial));
            }
            for (record, source, ledger, partial) in disk_observations {
                assert_eq!(
                    record["schema_version"], 3,
                    "R6: failed real HTTP attempt must survive the actor/disk handoff"
                );
                assert_eq!(source["responses"].as_array().unwrap().len(), 1);
                assert!(
                    source["responses"][0]["status"]
                        .get("PartialTerminal")
                        .is_some()
                );
                assert_eq!(source["responses"][0]["stream_complete"], false);
                let blocks = source["ordered_blocks"].as_array().unwrap();
                assert_eq!(blocks.len(), 3);
                assert_eq!(blocks[0]["state"], "ClosedFaithful");
                assert_eq!(blocks[1]["state"], "ClosedFaithful");
                assert!(blocks[2]["state"].get("Unavailable").is_some());
                assert_eq!(
                    partial,
                    native_history_frames()[9]["delta"]["partial_json"],
                    "R6: an open input block must retain its bounded accepted JSON fragment"
                );
                assert_eq!(ledger["usage"].as_array().unwrap().len(), 1);
                assert_eq!(ledger["usage"][0]["observed"]["input_tokens"], 11);
                assert_eq!(ledger["usage"][0]["observed"]["output_tokens"], 0);
                assert_eq!(
                    ledger["usage"][0]["observed"]["cache_creation_input_tokens"],
                    0
                );
                assert!(
                    ledger["usage"][0]["observed"]
                        .get("thinking_tokens")
                        .is_none()
                );
                assert_eq!(ledger["usage"][0]["http_dispatches"], 1);
            }
            native_history_retry_disk_matrix().await;
        })
        .await;
}

async fn native_history_retry_disk_matrix() {
    for last in ["complete", "failed", "http-init", "zero-block"] {
        let server = MockInferenceServer::start().await.unwrap();
        let mut failed = native_history_frames()[..10].to_vec();
        failed.push(json!({"type":"error","error":{"type":"invalid_request_error","message":"native fixture stream failed"}}));
        server.enqueue_response("/v1/messages", native_history_script(failed.clone()));
        server.enqueue_response("/v1/messages", match last {
            "complete" => native_history_script(native_history_frames()),
            "failed" => native_history_script(failed),
            "http-init" => ScriptedResponse::json(503, json!({"error":{"type":"server_error","message":"native fixture initialization failed"}})),
            "zero-block" => native_history_script(vec![
                native_history_frames()[0].clone(),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":7}}),
                json!({"type":"message_stop"}),
            ]),
            _ => unreachable!(),
        });
        let session = NativeHistorySession::with_retries(&server, 2).await;
        let result = tokio::time::timeout(NATIVE_TIMEOUT, session.sample_outcome())
            .await
            .unwrap();
        assert_eq!(result.is_ok(), last == "complete");
        if let Ok(SamplerTurnOutcome::Response(response, metrics)) = result {
            session
                .actor
                .record_response_token_usage(&response, Some(metrics.time_to_last_byte_ms));
            session
                .actor
                .record_response_items(response.items, response.usage.is_some())
                .await;
        }
        session.actor.chat_state_handle.get_conversation().await;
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
        assert_eq!(
            server.messages_request_count(),
            2,
            "one permitted ordinary retry"
        );
        let bytes =
            std::fs::read(session.directory.path().join("native_history/current.json")).unwrap();
        let record: Value = serde_json::from_slice(&bytes).unwrap();
        let source = native_blob(session.directory.path(), &record["source"]);
        let ledger = native_blob(session.directory.path(), &record["ledger"]);
        let responses = source["responses"].as_array().unwrap();
        let usage = ledger["usage"].as_array().unwrap();
        assert_eq!(
            usage.len(),
            2,
            "every distinct failed/retried attempt is accounted once"
        );
        assert_eq!(usage[0]["attempt"], 1);
        assert_eq!(usage[1]["attempt"], 2);
        assert_eq!(usage[0]["http_dispatches"], 1);
        assert_eq!(usage[1]["http_dispatches"], 1);
        assert_eq!(usage[0]["observed"]["output_tokens"], 0);
        assert!(responses[0]["status"].get("PartialTerminal").is_some());
        if last == "http-init" {
            assert_eq!(
                responses.len(),
                1,
                "HTTP initialization failure must not invent a provider response"
            );
            assert!(usage[1]["observed"].as_object().unwrap().is_empty());
            assert!(usage[1]["response_occurrence"].is_null());
        } else {
            assert_eq!(responses.len(), 2);
            assert_ne!(responses[0]["occurrence"], responses[1]["occurrence"]);
            assert_eq!(
                responses[0]["provider_response_id"],
                responses[1]["provider_response_id"]
            );
            if last == "complete" {
                assert_eq!(responses[1]["status"], "Accepted");
            } else {
                assert!(responses[1]["status"].get("PartialTerminal").is_some());
            }
            if last == "zero-block" {
                assert_eq!(responses[1]["block_start"], responses[1]["block_end"]);
            }
        }
        for group in ledger["groups"].as_array().unwrap() {
            let members = group["members"].as_array().unwrap();
            if let Some(first) = members.first() {
                assert!(
                    members
                        .iter()
                        .all(|member| member["response"] == first["response"]),
                    "a retry must not close a group with a prior failed attempt's members"
                );
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_cancelled_attempt_keeps_source_only() {
    tokio::task::LocalSet::new().run_until(async {
        use xai_grok_test_support::{InferenceEndpoint, InferenceRequestMatcher};
        let server = MockInferenceServer::start().await.unwrap();
        let mut frames = native_history_frames()[..11].to_vec();
        frames.push(json!({"type":"ping"}));
        let mut blocked = server.expect_response_blocked("native-cancel",
            InferenceRequestMatcher::foreground(InferenceEndpoint::Messages), native_history_script(frames));
        let session = Arc::new(NativeHistorySession::new(&server).await);
        let running = session.clone();
        let collector = tokio::task::spawn_local(async move { running.sample_outcome().await });
        tokio::time::timeout(NATIVE_TIMEOUT, blocked.wait_blocked()).await.unwrap();
        loop {
            let notified = session.observed_changed.notified();
            if session.observed.lock().unwrap().iter().any(|event| matches!(event,
                xai_grok_sampler::SamplingEvent::MessagesToolSearchDisplay { .. })) { break; }
            tokio::time::timeout(NATIVE_TIMEOUT, notified).await.unwrap();
        }
        let original_turn = session.actor.current_turn_number.get();
        session.actor.cancel_active_sampling_requests();
        session.actor.current_turn_number.set(original_turn + 1);
        session.actor.chat_state_handle.push_user_message_and_ack(ConversationItem::user("next turn")).await;
        collector.abort();
        assert!(matches!(collector.await, Err(error) if error.is_cancelled()), "dropping the real collector must cancel its task");
        loop {
            let notified = session.native_end_processed.notified();
            if session.native_ended.load(std::sync::atomic::Ordering::SeqCst) { break; }
            tokio::time::timeout(NATIVE_TIMEOUT, notified).await.unwrap();
        }
        blocked.release();
        assert_eq!(server.messages_request_count(), 1);
        let observed = session.observed.lock().unwrap();
        assert!(observed.iter().any(|event| matches!(event,
            xai_grok_sampler::SamplingEvent::Failed { error, .. } if error.message == "request cancelled" && !error.is_retryable)));
        assert!(!observed.iter().any(|event| matches!(event,
            xai_grok_sampler::SamplingEvent::Completed { .. } | xai_grok_sampler::SamplingEvent::Retrying { .. })));
        drop(observed);
        let bytes = std::fs::read(session.directory.path().join("native_history/current.json")).unwrap_or_default();
        let record: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(record["schema_version"], 3, "R6: UI revocation must not drop valid old-lease source evidence");
        let source = native_blob(session.directory.path(), &record["source"]);
        let active = native_blob(session.directory.path(), &record["active"]);
        let ledger = native_blob(session.directory.path(), &record["ledger"]);
        assert_eq!(source["responses"].as_array().unwrap().len(), 1);
        assert_eq!(source["responses"][0]["status"]["PartialTerminal"], "Cancelled");
        assert_eq!(source["responses"][0]["stream_complete"], false);
        assert_eq!(source["ordered_blocks"][0]["coordinates"]["turn"], original_turn);
        assert!(active["view_links"].as_array().unwrap().is_empty());
        assert_eq!(ledger["usage"].as_array().unwrap().len(), 1);
        assert_eq!(ledger["usage"][0]["observed"]["output_tokens"], 0);
        let native = session.actor.chat_state_handle.read_native_history().await.unwrap();
        let generation = native.checkpoint.as_ref().unwrap().record.generation;
        let event = session.observed.lock().unwrap().iter().find_map(|event| match event {
            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence { request_id, lease,
                evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(attempt) } =>
                Some((request_id.clone(), lease.clone(), attempt.clone())),
            _ => None,
        }).unwrap();
        let replay = session.actor.chat_state_handle.append_native_evidence(event.0.as_str().into(), event.1.clone(),
            xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(event.2.clone())).await.unwrap();
        assert_eq!(replay, xai_chat_state::persistence::native::NativeAppendAck::Unchanged);
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let wrong_request = session.actor.chat_state_handle.append_native_evidence("wrong-request".into(), event.1.clone(), NativeEvidenceEvent::Attempt(event.2.clone())).await;
        assert_eq!(wrong_request, Err(NativeUnavailable::StaleHistory));
        for lineage in [event.1.lineage(), "other-lineage"] {
            let forged = NativeCaptureLease::issue(lineage.into(), event.0.as_str().into(), event.1.turn(), event.1.ordinal(), NATIVE_SOURCE_BYTES);
            let wrong_lease = session.actor.chat_state_handle.append_native_evidence(event.0.as_str().into(), forged, NativeEvidenceEvent::Attempt(event.2.clone())).await;
            assert_eq!(wrong_lease, Err(NativeUnavailable::StaleHistory));
        }
        let mut conflicting = event.2.as_ref().clone();
        conflicting.usage.insert("input_tokens".into(), json!(999));
        let conflict = session.actor.chat_state_handle.append_native_evidence(event.0.as_str().into(), event.1, NativeEvidenceEvent::Attempt(Arc::new(conflicting))).await;
        assert_eq!(conflict, Err(NativeUnavailable::ConflictingObservation));

        assert_eq!(session.actor.chat_state_handle.read_native_history().await.unwrap().checkpoint.unwrap().record.generation, generation);
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_evidence_ack_failure_preserves_sampling_terminal() {
    tokio::task::LocalSet::new().run_until(async {
        for policy in [NativeAckPolicy::WriteFailure, NativeAckPolicy::LoseReply, NativeAckPolicy::HoldReply] {
            let server = MockInferenceServer::start().await.unwrap();
            let mut frames = native_history_frames()[..10].to_vec();
            frames.push(json!({"type":"error","error":{"type":"invalid_request_error","message":"native fixture stream failed"}}));
            server.enqueue_response("/v1/messages", native_history_script(frames));
            let session = NativeHistorySession::with_ack_policy(&server, policy).await;
            if matches!(policy, NativeAckPolicy::WriteFailure) {
                std::fs::create_dir(session.directory.path().join("native_history")).unwrap();
                std::fs::write(session.directory.path().join("native_history/blobs"), b"not a directory").unwrap();
            }
            let result = tokio::time::timeout(NATIVE_TIMEOUT, session.sample_outcome()).await.unwrap();
            assert!(result.is_err());
            loop {
                let notified = session.native_end_processed.notified();
                if session.native_ended.load(std::sync::atomic::Ordering::SeqCst) { break; }
                tokio::time::timeout(NATIVE_TIMEOUT, notified).await.unwrap();
            }
            let observed = session.observed.lock().unwrap();
            let terminal = observed.iter().find_map(|event| match event {
                xai_grok_sampler::SamplingEvent::Failed { error, .. } => Some(error),
                _ => None,
            }).unwrap();
            let expected = xai_grok_sampling_types::SamplingError::StreamError {
                error_type: "invalid_request_error".into(), message: "native fixture stream failed".into(), code: None,
            };
            assert_eq!(serde_json::to_value(terminal).unwrap(), serde_json::to_value(xai_grok_sampler::SamplingErrorInfo::from(&expected)).unwrap());
            assert!(!observed.iter().any(|event| matches!(event, xai_grok_sampler::SamplingEvent::Completed { .. })));
            drop(observed);
            let acknowledged = session.actor.chat_state_handle.read_native_history().await;
            match policy {
                NativeAckPolicy::WriteFailure => {
                    assert!(
                        acknowledged.is_err(),
                        "R6: known-bad WriteFailure (Persistence) must stay failed closed and never publish a ready generation"
                    );
                    assert!(!session.directory.path().join("native_history/current.json").exists());
                }
                NativeAckPolicy::HoldReply => {
                    // The FIFO proxy parks forever (`std::future::pending()`), so the C1
                    // FIFO-barriered reload cannot drain behind the stalled write and stays failed
                    // closed (`Indeterminate`).
                    assert!(
                        acknowledged.is_err(),
                        "R6 / C1: while the FIFO persistence channel is still blocked by HoldReply, reload must stay failed closed"
                    );
                    let bytes = std::fs::read(session.directory.path().join("native_history/current.json")).unwrap();
                    let record: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(record["generation"], 1, "lost ACK is indeterminate, not proof that disk did not commit");
                }
                NativeAckPolicy::LoseReply => {
                    let bytes = std::fs::read(session.directory.path().join("native_history/current.json")).unwrap();
                    let record: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(record["generation"], 1, "lost ACK is indeterminate, not proof that disk did not commit");
                    // Owner policy (3:03 PM ET): once the FIFO channel drains and the re-read
                    // confirms disk committed generation 1 matching memory, the unknown-outcome
                    // `Indeterminate` state clears and reloads generation 1 from disk.
                    let recovered = acknowledged.expect(
                        "owner policy: FIFO-barriered re-read recovers after unknown-outcome LoseReply when disk matches"
                    );
                    assert_eq!(
                        recovered.checkpoint.as_ref().map(|cp| cp.record.generation),
                        Some(1)
                    );
                }
                NativeAckPolicy::Pass => unreachable!(),
            }
        }
    }).await;
}

async fn native_history_live_ledger_reload() {
    use crate::session::storage::StorageAdapter;
    let server = MockInferenceServer::start().await.unwrap();
    let mut frames = native_history_frames();
    frames.splice(15..15, [
        json!({"type":"content_block_start","index":5,"content_block":{
            "type":"tool_use","id":"client_waiting","name":"read_file","input":{"path":"not-executed"}}}),
        json!({"type":"content_block_stop","index":5}),
    ]);
    frames[17]["delta"]["stop_reason"] = json!("tool_use");
    server.enqueue_response("/v1/messages", native_history_script(frames));
    let session = NativeHistorySession::new(&server).await;
    tokio::time::timeout(NATIVE_TIMEOUT, session.sample())
        .await
        .unwrap();
    assert_eq!(server.messages_request_count(), 1);
    let info = crate::session::info::Info {
        id: session.actor.session_info.id.clone(),
        cwd: session.actor.session_info.cwd.clone(),
    };
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let root: Value = serde_json::from_slice(
        &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
    )
    .unwrap();
    let ledger = native_blob(session.directory.path(), &root["ledger"]);
    assert_eq!(
        ledger["lifecycle"]["waiting_clients"][0]["client_id"],
        "client_waiting"
    );
    assert_eq!(
        ledger["lifecycle"]["waiting_clients"][0]["delivery"],
        "Waiting"
    );
    assert!(ledger["lifecycle"]["waiting_clients"][0]["result"].is_null());
    assert!(
        ledger["lifecycle"]["terminal"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    assert!(
        ledger["lifecycle"]["exchanges"]
            .as_object()
            .unwrap()
            .values()
            .any(|state| state == "LiveBound")
    );
    assert_eq!(ledger["groups"][0]["members"].as_array().unwrap().len(), 2);
    assert_eq!(ledger["groups"][0]["state"], "Completed");
    let path = session
        .directory
        .path()
        .join("native_history/blobs")
        .join(format!(
            "{}.json",
            root["ledger"]["digest"].as_str().unwrap()
        ));
    let original = std::fs::read(&path).unwrap();
    for field in ["client", "delivery", "membership"] {
        let mut changed = ledger.clone();
        match field {
            "client" => {
                changed["lifecycle"]["waiting_clients"][0]["client_id"] = json!("wrong-client")
            }
            "delivery" => {
                changed["lifecycle"]["waiting_clients"][0]["delivery"] = json!("Delivered")
            }
            "membership" => changed["groups"][0]["members"][0]["block"] = json!(99),
            _ => unreachable!(),
        }
        std::fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        let full = adapter.load_session(&info).await;
        let light = adapter.load_session_without_updates(&info).await;
        std::fs::write(&path, &original).unwrap();
        assert!(
            full.is_err() && light.is_err(),
            "SC2-C1: {field} must be inside the verified ledger partition"
        );
    }
    adapter.load_session(&info).await.unwrap();
    adapter.load_session_without_updates(&info).await.unwrap();
}

async fn u2_metadata_candidate(
    session: &NativeHistorySession,
) -> xai_chat_state::persistence::native::NativeWrite {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let stored = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let (lease, mut observed) = session
        .observed
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                lease,
                evidence: NativeEvidenceEvent::Attempt(attempt),
                ..
            } => Some((lease.clone(), attempt.as_ref().clone())),
            _ => None,
        })
        .unwrap();
    observed.attempt += 1;
    observed.blocks.clear();
    observed.view_roles.clear();
    observed.response_started = false;
    observed.provider_response_id = None;
    observed.source_stop_reason = None;
    observed.stream_complete = false;
    observed.status = NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed);
    observed.messages_metadata = xai_grok_sampling_types::conversation::native_search_history::NativeMessagesCapture::empty_failed();
    observed.usage.clear();
    let items = session.actor.chat_state_handle.get_conversation().await;
    let candidate = xai_chat_state::persistence::native::NativeCheckpoint::append(
        Some(&stored),
        &lease,
        &[Arc::new(observed)],
        &items,
    )
    .unwrap();
    xai_chat_state::persistence::native::NativeWrite {
        previous_generation: stored.record.generation,
        transaction: format!("u2-metadata-{}", candidate.record.generation),
        checkpoint: Arc::new(candidate),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_disk_recovery_keeps_acknowledged_generation() {
    tokio::task::LocalSet::new().run_until(async {
        use crate::session::storage::{StorageAdapter, SessionUpdate};
        u2_disk_transaction_matrix().await;
        u2_disk_extra_bytes_refuse_before_copy().await;
        for fault in ["backup", "staging", "file-sync", "directory-sync"] {
            let server = MockInferenceServer::start().await.unwrap();
            server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
            let session = NativeHistorySession::new(&server).await;
            session.sample().await;
            let directory = session.directory.path().join("native_history");
            let current = std::fs::read(directory.join("current.json")).unwrap();
            let authority_bytes = std::fs::read(directory.join("authority.json")).unwrap_or_default();
            let authority: Value = serde_json::from_slice(&authority_bytes).unwrap_or(Value::Null);
            assert_eq!(authority["high_water"], 1, "U2: real JSONL acknowledgement requires an independent durable generation authority");
            let info = crate::session::info::Info { id: session.actor.session_info.id.clone(), cwd: session.actor.session_info.cwd.clone() };
            let mut adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
            let write = u2_metadata_candidate(&session).await;
            match fault {
                "backup" => { std::fs::create_dir(directory.join("backup.json")).unwrap(); }
                "staging" => {
                    let stage = directory.join("staging.json");
                    if stage.is_file() { std::fs::remove_file(&stage).unwrap(); }
                    std::fs::create_dir(stage).unwrap();
                }
                "file-sync" => { adapter = adapter.with_file_sync_probe(|| Err(std::io::Error::other("injected native file sync"))); }
                "directory-sync" => { adapter = adapter.with_parent_sync_probe(|| Err(std::io::Error::other("injected native directory sync"))); }
                _ => unreachable!(),
            }
            let result = adapter.persist_native_generation_and_ack(&info, write).await;
            assert!(result.is_err(), "U2: {fault} must not acknowledge a candidate");
            assert_eq!(std::fs::read(directory.join("current.json")).unwrap(), current, "{fault} preserves current generation");
            assert_eq!(std::fs::read(directory.join("authority.json")).unwrap(), authority_bytes, "{fault} preserves authority");
        }

        let server = MockInferenceServer::start().await.unwrap();
        for _ in 0..2 { server.enqueue_response("/v1/messages", native_history_script(native_history_frames())); }
        let session = NativeHistorySession::new(&server).await;
        session.sample().await;
        session.sample().await;
        let info = crate::session::info::Info { id: session.actor.session_info.id.clone(), cwd: session.actor.session_info.cwd.clone() };
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
        let directory = session.directory.path().join("native_history");
        let authority = std::fs::read(directory.join("authority.json")).unwrap();
        let current = std::fs::read(directory.join("current.json")).unwrap();
        let backup = std::fs::read(directory.join("backup.json")).unwrap();
        std::fs::write(directory.join("current.json"), &backup).unwrap();
        let recovered = adapter.read_native_history(&info).await.unwrap().checkpoint.unwrap();
        assert_eq!(recovered.record.generation, 2, "a stale backup must not demote the high-water");
        assert_eq!(recovered.ledger.usage.len(), 2);
        std::fs::write(directory.join("staging.json"), b"{partial staging").unwrap();
        assert_eq!(adapter.read_native_history(&info).await.unwrap().checkpoint.unwrap().record.generation, 2);
        std::fs::write(directory.join("current.json"), &current).unwrap();
        adapter.load_session(&info).await.unwrap();
        adapter.load_session_without_updates(&info).await.unwrap();
        assert_eq!(std::fs::read(directory.join("authority.json")).unwrap(), authority);

        adapter.append_update(&info, &SessionUpdate::Acp(Box::new(acp::SessionNotification::new(info.id.clone(),
            acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new("rebuild user")))))))).await.unwrap();
        adapter.append_update(&info, &SessionUpdate::Acp(Box::new(acp::SessionNotification::new(info.id.clone(),
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new("rebuild assistant")))))))).await.unwrap();
        let chat = session.directory.path().join("chat_history.jsonl");
        std::fs::remove_file(&chat).unwrap();
        std::fs::remove_file(directory.join("authority.json")).unwrap();
        std::fs::remove_file(directory.join("current.json")).unwrap();
        let full = adapter.load_session(&info).await;
        let light = adapter.load_session_without_updates(&info).await;
        assert!(full.is_err() && light.is_err(), "missing required authority is not legacy recovery");
        assert!(!chat.exists(), "N17: ACP reconstruction must not run before native authority validation");
    }).await;
}

async fn u2_disk_transaction_matrix() {
    use crate::session::storage::StorageAdapter;
    use xai_chat_state::persistence::native::{NativeAppendAck, digest};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let session = NativeHistorySession::new(&server).await;
    session.sample().await;
    let info = crate::session::info::Info {
        id: session.actor.session_info.id.clone(),
        cwd: session.actor.session_info.cwd.clone(),
    };
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let directory = session.directory.path().join("native_history");
    let write = u2_metadata_candidate(&session).await;
    let old_authority = std::fs::read(directory.join("authority.json")).unwrap();
    let old_current = std::fs::read(directory.join("current.json")).unwrap();
    let chat = session.directory.path().join("chat_history.jsonl");
    let old_chat = std::fs::read(&chat).unwrap();
    let changed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let changed_probe = changed.clone();
    let raced_chat = chat.clone();
    let race = adapter.clone().with_file_sync_probe(move || {
        if !changed_probe.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let mut bytes = serde_json::to_vec(&ConversationItem::user("changed prefix")).unwrap();
            bytes.push(b'\n');
            std::fs::write(&raced_chat, bytes)?;
        }
        Ok(())
    });
    assert_eq!(
        race.persist_native_generation_and_ack(&info, write.clone())
            .await,
        Err(NativeUnavailable::StaleHistory),
        "U2: a history revision race is checked again before publishing authority"
    );
    assert!(changed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        std::fs::read(directory.join("authority.json")).unwrap(),
        old_authority
    );
    assert_eq!(
        std::fs::read(directory.join("current.json")).unwrap(),
        old_current
    );
    std::fs::write(&chat, &old_chat).unwrap();

    let (entered, reached) = tokio::sync::oneshot::channel();
    let entered = Arc::new(std::sync::Mutex::new(Some(entered)));
    let (release, gate) = std::sync::mpsc::channel();
    let gate = Arc::new(std::sync::Mutex::new(gate));
    let blocker = adapter.clone().with_file_sync_probe(move || {
        if let Some(entered) = entered.lock().unwrap().take() {
            entered.send(()).unwrap();
            gate.lock().unwrap().recv().unwrap();
        }
        Ok(())
    });
    let competing = adapter.clone();
    let commit_info = info.clone();
    let commit_write = write.clone();
    let first = tokio::task::spawn_local(async move {
        blocker
            .persist_native_generation_and_ack(&commit_info, commit_write)
            .await
    });
    tokio::time::timeout(NATIVE_TIMEOUT, reached)
        .await
        .unwrap()
        .unwrap();
    let second = competing
        .persist_native_generation_and_ack(&info, write.clone())
        .await;
    release.send(()).unwrap();
    assert_eq!(
        second,
        Err(NativeUnavailable::Indeterminate),
        "U2: only one disk transaction may own staging and backup"
    );
    let committed = first.await.unwrap().unwrap();
    assert!(matches!(
        committed,
        NativeAppendAck::Applied { generation: 2, .. }
    ));
    let before_retry: std::collections::BTreeMap<_, _> = std::fs::read_dir(directory.join("blobs"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), std::fs::read(entry.path()).unwrap())
        })
        .collect();
    assert_eq!(
        adapter
            .persist_native_generation_and_ack(&info, write.clone())
            .await
            .unwrap(),
        committed,
        "U2: a lost acknowledgement reconciles the same transaction, not a new occurrence"
    );
    let after_retry: std::collections::BTreeMap<_, _> = std::fs::read_dir(directory.join("blobs"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), std::fs::read(entry.path()).unwrap())
        })
        .collect();
    assert_eq!(
        after_retry, before_retry,
        "U2: retries create no uncharged checkpoint copy"
    );
    let loaded = adapter
        .read_native_history(&info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert_eq!(loaded.record.generation, 2);
    assert_eq!(
        loaded.ledger.usage.len(),
        2,
        "U2: metadata-only transactions preserve usage once"
    );
    assert_eq!(loaded.record.source.digest, loaded.ledger.source_digest);
    assert_eq!(loaded.record.active.digest, loaded.ledger.active_digest);
    assert_eq!(loaded.record.high_water, 2);
    let terminals = loaded.ledger.lifecycle.terminal.clone();
    assert!(
        !terminals.is_empty(),
        "U2: the metadata-only failure has a durable terminal tombstone"
    );
    let stale_backup = std::fs::read(directory.join("backup.json")).unwrap();
    std::fs::write(directory.join("current.json"), stale_backup).unwrap();
    let recovered = adapter
        .read_native_history(&info)
        .await
        .expect("U2: stale-backup recovery retains current terminal authority")
        .checkpoint
        .unwrap();
    assert_eq!(recovered.record.high_water, 2);
    assert_eq!(
        recovered.ledger.lifecycle.terminal, terminals,
        "U2: an older backup never forgets terminal tombstones"
    );
    let mut stale = write;
    stale.transaction.push_str("-different");
    assert_eq!(
        adapter
            .persist_native_generation_and_ack(&info, stale)
            .await,
        Err(NativeUnavailable::StaleHistory)
    );
    let authority: Value =
        serde_json::from_slice(&std::fs::read(directory.join("authority.json")).unwrap()).unwrap();
    let raw = std::fs::read(directory.join("blobs").join(format!(
        "{}.json",
        authority["checkpoint"]["digest"].as_str().unwrap()
    )))
    .unwrap();
    assert_eq!(
        digest(&raw),
        authority["checkpoint"]["digest"].as_str().unwrap()
    );
    assert_eq!(
        raw.last().copied(),
        Some(b'}'),
        "U2: compact checkpoint bytes carry no framing newline"
    );

    let next = loaded
        .with_snapshot(
            b"{\"messages\":[],\"tools\":[]}",
            loaded.source.producing_bindings[0].origin_ref.clone(),
        )
        .unwrap();
    let candidate = xai_chat_state::persistence::native::NativeWrite {
        previous_generation: 2,
        transaction: "u2-indeterminate-directory-sync".into(),
        checkpoint: Arc::new(next),
    };
    // With batched blob directory syncs (`s3_sync_parents`), parent barriers before authority
    // publication are: 1 (backup.json) + 1 (blobs/) + 1 (staging.json) + 1 (authority.json) = 4.
    let probe_directory = directory.clone();
    let probe_digest = xai_chat_state::persistence::native::digest(&candidate.checkpoint.bytes);
    let authority_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed_hit = authority_hit.clone();
    let uncertain = adapter.clone().with_parent_sync_probe(move || {
        let authority: Value = serde_json::from_slice(&std::fs::read(
            probe_directory.join("authority.json"),
        )?)?;
        if authority["checkpoint"]["digest"] == probe_digest {
            observed_hit.store(true, std::sync::atomic::Ordering::SeqCst);
            Err(std::io::Error::other("injected authority directory sync"))
        } else {
            Ok(())
        }
    });
    assert_eq!(
        uncertain
            .persist_native_generation_and_ack(&info, candidate.clone())
            .await,
        Err(NativeUnavailable::Indeterminate),
        "U2: authority publication without its directory barrier is indeterminate, not Applied"
    );
    assert!(authority_hit.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        adapter
            .persist_native_generation_and_ack(&info, candidate)
            .await
            .unwrap(),
        NativeAppendAck::Applied {
            generation: 3,
            digest: adapter
                .read_native_history(&info)
                .await
                .unwrap()
                .checkpoint
                .map(|p| digest(&p.bytes))
                .unwrap(),
        }
    );
}

async fn u2_disk_extra_bytes_refuse_before_copy() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for source in [true, false] {
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response(
            "/v1/messages",
            native_history_script(native_history_frames()),
        );
        let session = NativeHistorySession::new(&server).await;
        session.sample().await;
        let info = crate::session::info::Info {
            id: session.actor.session_info.id.clone(),
            cwd: session.actor.session_info.cwd.clone(),
        };
        let directory = session.directory.path().join("native_history");
        let authority = std::fs::read(directory.join("authority.json")).unwrap();
        let current = std::fs::read(directory.join("current.json")).unwrap();
        let limit = if source {
            NATIVE_SOURCE_BYTES
        } else {
            NATIVE_CONTROL_BYTES
        };
        let payload = serde_json::to_vec(&"x".repeat(limit as usize - 1)).unwrap();
        assert_eq!(payload.len() as u64, limit + 1);
        let path = if source {
            directory.join("blobs/orphan-source.json")
        } else {
            directory.join("control-growth.json")
        };
        std::fs::write(path, &payload).unwrap();
        let copies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = copies.clone();
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        )
        .with_file_sync_probe(move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let candidate = u2_metadata_candidate(&session).await;
        assert_eq!(
            adapter
                .persist_native_generation_and_ack(&info, candidate)
                .await,
            Err(NativeUnavailable::Capacity),
            "U2: all retained physical bytes, including incomplete staging residues, remain charged"
        );
        assert_eq!(
            copies.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "U2: reject physical over-capacity before making a backup or staging copy"
        );
        assert_eq!(
            std::fs::read(directory.join("authority.json")).unwrap(),
            authority
        );
        assert_eq!(
            std::fs::read(directory.join("current.json")).unwrap(),
            current
        );
    }
}

#[cfg(unix)]
struct NativeLockInheritedChild {
    control: std::os::unix::net::UnixStream,
    worker: Option<std::thread::JoinHandle<std::io::Result<std::process::ExitStatus>>>,
}

#[cfg(unix)]
impl NativeLockInheritedChild {
    fn hold_before_exec() -> std::io::Result<Self> {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        let (control, child) = std::os::unix::net::UnixStream::pair()?;
        control.set_read_timeout(Some(NATIVE_TIMEOUT))?;
        control.set_write_timeout(Some(NATIVE_TIMEOUT))?;
        let parent_fd = control.as_raw_fd();
        let child_fd = child.as_raw_fd();
        let worker = std::thread::spawn(move || {
            let _child = child;
            let mut command = std::process::Command::new("/usr/bin/true");
            // SAFETY: the child uses only async-signal-safe descriptor operations before exec.
            unsafe {
                command.pre_exec(move || {
                    libc::close(parent_fd);
                    let byte = 1u8;
                    loop {
                        if libc::write(child_fd, (&byte as *const u8).cast(), 1) == 1 {
                            break;
                        }
                        let error = std::io::Error::last_os_error();
                        if error.kind() != std::io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                    let mut release = 0u8;
                    loop {
                        match libc::read(child_fd, (&mut release as *mut u8).cast(), 1) {
                            0 | 1 => return Ok(()),
                            _ => {
                                let error = std::io::Error::last_os_error();
                                if error.kind() != std::io::ErrorKind::Interrupted {
                                    return Err(error);
                                }
                            }
                        }
                    }
                });
            }
            // status() reaps the child; the guard joins this thread on every exit.
            command.status()
        });
        let mut held = Self {
            control,
            worker: Some(worker),
        };
        held.control.read_exact(&mut [0])?;
        Ok(held)
    }

    fn release_and_wait(mut self) -> std::io::Result<std::process::ExitStatus> {
        use std::io::Write;
        self.control.write_all(&[1])?;
        self.worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| std::io::Error::other("inherited-lock child worker panicked"))?
    }
}

#[cfg(unix)]
impl Drop for NativeLockInheritedChild {
    fn drop(&mut self) {
        use std::io::Write;
        if let Some(worker) = self.worker.take() {
            let _ = self.control.write_all(&[1]);
            let _ = worker.join();
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn native_history_retry_releases_inherited_transaction_lock() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::session::storage::StorageAdapter;
            use xai_chat_state::persistence::native::{NativeAppendAck, digest};
            use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

            let server = MockInferenceServer::start().await.unwrap();
            server.enqueue_response(
                "/v1/messages",
                native_history_script(native_history_frames()),
            );
            let session = NativeHistorySession::new(&server).await;
            session.sample().await;
            let info = crate::session::info::Info {
                id: session.actor.session_info.id.clone(),
                cwd: session.actor.session_info.cwd.clone(),
            };
            let directory = session.directory.path().join("native_history");
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                session.directory.path().to_path_buf(),
            );
            let candidate = u2_metadata_candidate(&session).await;
            let expected = NativeAppendAck::Applied {
                generation: candidate.checkpoint.record.generation,
                digest: digest(&candidate.checkpoint.bytes),
            };
            let barriers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let probe = barriers.clone();
            let inherited = Arc::new(std::sync::Mutex::new(None));
            let held = inherited.clone();
            let trace = Arc::new(std::sync::Mutex::new(Vec::new()));
            let observed_trace = trace.clone();
            let injected = Arc::new(std::sync::Mutex::new(None));
            let observed_injection = injected.clone();
            let probe_directory = directory.clone();
            let candidate_bytes = candidate.checkpoint.bytes.clone();
            let candidate_digest = digest(&candidate_bytes);
            let probe_digest = candidate_digest.clone();
            let old_authority: Value = serde_json::from_slice(
                &std::fs::read(directory.join("authority.json")).unwrap(),
            )
            .unwrap();
            assert_ne!(old_authority["checkpoint"]["digest"], candidate_digest);
            let uncertain = adapter.clone().with_parent_sync_probe(move || {
                let index = probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let authority: Value = serde_json::from_slice(&std::fs::read(
                    probe_directory.join("authority.json"),
                )?)?;
                // Parent probes run after rename and before the directory durability barrier.
                let at_authority = authority["checkpoint"]["digest"] == probe_digest;
                let operation = if at_authority {
                    "authority-directory-sync"
                } else {
                    "pre-authority-durability-barrier"
                };
                observed_trace.lock().unwrap().push(json!({"index": index, "operation": operation}));
                if at_authority {
                    *observed_injection.lock().unwrap() = Some(json!({
                        "index": index,
                        "operation": operation,
                        "checkpoint_digest": authority["checkpoint"]["digest"],
                        "staging_is_candidate": std::fs::read(probe_directory.join("staging.json"))? == candidate_bytes.as_ref(),
                        "current_is_candidate": std::fs::read(probe_directory.join("current.json"))? == candidate_bytes.as_ref(),
                    }));
                    *held.lock().unwrap() = Some(NativeLockInheritedChild::hold_before_exec()?);
                    Err(std::io::Error::other("injected authority directory sync"))
                } else {
                    Ok(())
                }
            });
            let ambiguous = uncertain
                .persist_native_generation_and_ack(&info, candidate.clone())
                .await;
            let retry = adapter
                .persist_native_generation_and_ack(&info, candidate)
                .await;
            let child = inherited.lock().unwrap().take().unwrap();
            assert!(child.release_and_wait().unwrap().success());
            let trace = trace.lock().unwrap();
            let authority_barrier = trace
                .iter()
                .position(|entry| entry["operation"] == "authority-directory-sync")
                .expect("R11: authority-directory fault must fire")
                + 1;
            let injection = injected.lock().unwrap().take().expect("R11: fault injection recorded");
            eprintln!("R11_OPERATION_TRACE {}", json!({"operations": *trace, "injection": injection}));
            assert_eq!(injection["operation"], "authority-directory-sync");
            assert_eq!(injection["index"], authority_barrier);
            assert_eq!(injection["checkpoint_digest"], candidate_digest);
            assert_eq!(injection["staging_is_candidate"], true);
            assert_eq!(injection["current_is_candidate"], false);
            assert_eq!(trace.iter().filter(|entry| entry["operation"] == "authority-directory-sync").count(), 1);
            assert_eq!(ambiguous, Err(NativeUnavailable::Indeterminate));
            assert_eq!(
                barriers.load(std::sync::atomic::Ordering::SeqCst),
                authority_barrier
            );
            assert_eq!(
                retry,
                Ok(expected),
                "R9: a completed transaction releases the inherited lock before reconciliation"
            );
            let stored = adapter
                .read_native_history(&info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            assert_eq!(stored.record.generation, 2);
            assert_eq!(stored.record.high_water, 2);
        })
        .await;
}

fn native_history_parent_pause_frames() -> Vec<serde_json::Value> {
    serde_json::json!([{"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "content": [], "model": "messages-compatible-model", "stop_reason": null, "usage": {"input_tokens": 10, "output_tokens": 0}}}, {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}, {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial answer"}}, {"type": "content_block_stop", "index": 0}, {"type": "message_delta", "delta": {"stop_reason": "pause_turn"}, "usage": {"output_tokens": 5, "input_tokens": 10}}, {"type": "message_stop"}]).as_array().unwrap().clone()
}

fn native_response_observation(response: &xai_grok_sampling_types::ConversationResponse) -> Value {
    json!({
        "items": response.items,
        "usage": response.usage,
        "stop_reason": response.stop_reason,
        "stop_message": response.stop_message,
        "message_id": response.message_id,
        "raw_stop_reason": response.raw_stop_reason,
        "stop_sequence": response.stop_sequence,
        "cost_usd_ticks": response.cost_usd_ticks,
        "message_chunks_emitted": response.message_chunks_emitted,
    })
}

async fn native_untracked_output(frames: Vec<Value>) -> Value {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(frames));
    let config = xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_retries: Some(0),
        max_completion_tokens: Some(4096),
        ..Default::default()
    };
    let (events, _received) = tokio::sync::mpsc::unbounded_channel();
    let sampler = xai_grok_sampler::SamplerActor::spawn(
        config.clone(),
        xai_grok_sampler::RetryPolicy {
            max_retries: 0,
            ..Default::default()
        },
        events,
    );
    let result = tokio::time::timeout(
        NATIVE_TIMEOUT,
        sampler.submit_and_collect_with_config(
            xai_grok_sampler::RequestId::random(),
            xai_grok_sampling_types::ConversationRequest {
                items: vec![ConversationItem::user("find the account")],
                ..Default::default()
            },
            config,
        ),
    )
    .await
    .unwrap();
    let (response, _) = result
        .result
        .expect("R10 F4: untracked typed output remains intact");
    assert_eq!(server.messages_request_count(), 1);
    assert_eq!(response.assistant_text(), "before\nafter");
    assert_eq!(response.usage.as_ref().unwrap().completion_tokens, 7);
    eprintln!("R10 F4: ordinary typed output and usage intact before disk capture assertion");
    native_response_observation(&response)
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_parent_pause_refusal_creates_no_record() {
    tokio::task::LocalSet::new().run_until(async {
        use crate::session::storage::StorageAdapter;
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(native_history_parent_pause_frames()));
        let session = NativeHistorySession::new(&server).await;
        assert!(session.sample_outcome().await.is_err());
        while !session.native_ended.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::timeout(NATIVE_TIMEOUT, session.native_end_processed.notified()).await.unwrap();
        }
        assert_eq!(server.messages_request_count(), 1);
        let events = session.observed.lock().unwrap();
        let failures: Vec<_> = events.iter().filter_map(|event| match event {
            xai_grok_sampler::SamplingEvent::Failed { error, .. } => Some(error),
            _ => None,
        }).collect();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].kind, xai_grok_sampler::SamplingErrorKind::IncompleteTurn);
        assert!(!failures[0].is_retryable);
        assert!(failures[0].message.contains("pause_turn"));
        assert!(!events.iter().any(|event| matches!(event,
            xai_grok_sampler::SamplingEvent::Completed { .. }
            | xai_grok_sampler::SamplingEvent::Retrying { .. }
            | xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(_), ..
            }
        )));
        drop(events);
        assert!(session.actor.chat_state_handle.read_native_history().await.unwrap().checkpoint.is_none());
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
        assert!(adapter.read_native_history(&session.actor.session_info).await.unwrap().checkpoint.is_none());
        assert!(!session.directory.path().join("native_history/current.json").exists());
    }).await;
}

use xai_chat_state as r10_chat_state;

type R10Checkpoint = r10_chat_state::persistence::native::NativeCheckpoint;

fn r10_blob_ref(
    kind: &str,
    bytes: &[u8],
) -> xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
    xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
        kind: kind.into(),
        byte_len: bytes.len() as u64,
        digest: r10_chat_state::persistence::native::digest(bytes),
    }
}

fn r10_put_blob(
    checkpoint: &mut R10Checkpoint,
    kind: &str,
    bytes: Vec<u8>,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef {
    let reference = r10_blob_ref(kind, &bytes);
    checkpoint
        .blob_kinds
        .insert(reference.digest.clone(), kind.into());
    checkpoint
        .blobs
        .insert(reference.digest.clone(), bytes.into());
    reference
}

fn r10_partition_bytes(checkpoint: &R10Checkpoint, partition: &str) -> u64 {
    checkpoint
        .blobs
        .iter()
        .filter(|(key, _)| {
            let kind = checkpoint.blob_kinds[*key].as_str();
            match partition {
                "source" => matches!(
                    kind,
                    "raw_block"
                        | "partial_input_json"
                        | "producing_binding"
                        | "eligible_schema"
                        | "eligible_snapshot"
                        | "source"
                ),
                "snapshot" => matches!(kind, "snapshot" | "snapshot_body"),
                _ => kind == partition,
            }
        })
        .map(|(_, bytes)| bytes.len() as u64)
        .sum()
}

fn r10_snapshot_body(bytes: usize) -> Vec<u8> {
    let mut body = serde_json::json!({"messages":[],"tools":[],"padding":""});
    let overhead = serde_json::to_vec(&body).unwrap().len();
    body["padding"] = serde_json::json!("x".repeat(bytes - overhead));
    let encoded = serde_json::to_vec(&body).unwrap();
    assert_eq!(encoded.len(), bytes);
    encoded
}

fn r10_snapshot_pair(seed: &R10Checkpoint) -> Vec<R10Checkpoint> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let binding = seed.source.producing_bindings[0].origin_ref.clone();
    let big = r10_snapshot_body(NATIVE_SNAPSHOT_PAYLOAD_BYTES as usize);
    let big_descriptor = NativeSnapshot {
        body: r10_blob_ref("snapshot_body", &big),
        tools: Some(NativeToolsRange {
            offset: 0,
            byte_len: 2,
            digest: r10_chat_state::persistence::native::digest(b"[]"),
        }),
        binding: binding.clone(),
    };
    let mut small_len = (NATIVE_SNAPSHOT_BYTES - NATIVE_SNAPSHOT_PAYLOAD_BYTES - 1024) as usize;
    for _ in 0..8 {
        let small = r10_snapshot_body(small_len);
        let first = seed.with_snapshot(&small, binding.clone()).unwrap();
        let mut second_descriptor = big_descriptor.clone();
        let tools_start = big
            .windows(b"\"tools\":[]".len())
            .position(|window| window == b"\"tools\":[]")
            .unwrap()
            + b"\"tools\":".len();
        second_descriptor.tools.as_mut().unwrap().offset = tools_start as u64;
        let predicted = r10_partition_bytes(&first, "snapshot")
            + big.len() as u64
            + serde_json::to_vec(&second_descriptor).unwrap().len() as u64;
        if predicted == NATIVE_SNAPSHOT_BYTES {
            let second = first.with_snapshot(&big, binding).unwrap();
            assert_eq!(
                r10_partition_bytes(&second, "snapshot"),
                NATIVE_SNAPSHOT_BYTES
            );
            return vec![first, second];
        }
        small_len =
            usize::try_from(small_len as i64 + NATIVE_SNAPSHOT_BYTES as i64 - predicted as i64)
                .unwrap();
    }
    panic!("snapshot fixture sizing did not converge");
}

fn r10_expand_source(checkpoint: &mut R10Checkpoint, target: u64) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let existing = r10_partition_bytes(checkpoint, "source");
    let mut padding = usize::try_from(target - existing - 4096).unwrap();
    for _ in 0..8 {
        let schema = serde_json::to_vec(&serde_json::json!({"type":"object","description":format!("é\n\"\\schema:{}", "x".repeat(padding)),"properties":{}})).unwrap();
        let identity = NativeEligibleSnapshot {
            version: 1,
            namespace_kind: NativeNamespaceKind::Mcp,
            qualified_namespace: "mcp.capacity".into(),
            child_name: "boundary".into(),
            schema: r10_blob_ref("eligible_schema", &schema),
            binding: checkpoint.source.producing_bindings[0].origin_ref.clone(),
        };
        let identity_bytes = serde_json::to_vec(&identity).unwrap();
        let mut source = checkpoint.source.clone();
        source.source_revision += 1;
        source.older_sources.push(checkpoint.record.source.clone());
        source
            .eligible_snapshots
            .push(r10_blob_ref("eligible_snapshot", &identity_bytes));
        let source_bytes = mss_u3_fixture_source_encoding(&source, &checkpoint.identity);
        let measured = existing
            + schema.len() as u64
            + identity_bytes.len() as u64
            + source_bytes.len() as u64;
        if measured == target {
            r10_put_blob(checkpoint, "eligible_schema", schema);
            r10_put_blob(checkpoint, "eligible_snapshot", identity_bytes);
            checkpoint.record.source = r10_put_blob(checkpoint, "source", source_bytes);
            checkpoint.record.lineage.source_digest = checkpoint.record.source.digest.clone();
            checkpoint.record.lineage.source_revision = source.source_revision;
            checkpoint.source = source;
            return;
        }
        padding = usize::try_from(padding as i64 + target as i64 - measured as i64).unwrap();
    }
    panic!("source fixture sizing did not converge");
}

fn r10_quota_candidate(
    seed: &R10Checkpoint,
    source_bytes: Option<u64>,
    active_bytes: Option<u64>,
    ledger_bytes: Option<u64>,
) -> R10Checkpoint {
    let mut checkpoint = seed.clone();
    checkpoint.record.previous_checkpoint = Some(r10_put_blob(
        &mut checkpoint,
        "checkpoint",
        seed.bytes.to_vec(),
    ));
    checkpoint.record.generation += 1;
    checkpoint.record.high_water = checkpoint.record.generation;
    if let Some(target) = source_bytes {
        r10_expand_source(&mut checkpoint, target);
    }
    if let Some(target) = active_bytes {
        let existing = r10_partition_bytes(&checkpoint, "active");
        checkpoint
            .active
            .loaded_invalidations
            .push("é\n\"\\invalidated:".into());
        let overhead = serde_json::to_vec(&checkpoint.active).unwrap().len() as u64;
        checkpoint
            .active
            .loaded_invalidations
            .last_mut()
            .unwrap()
            .push_str(&"x".repeat((target - existing - overhead) as usize));
        let bytes = serde_json::to_vec(&checkpoint.active).unwrap();
        checkpoint.record.active = r10_put_blob(&mut checkpoint, "active", bytes);
        assert_eq!(r10_partition_bytes(&checkpoint, "active"), target);
    }
    checkpoint.ledger.source_digest = checkpoint.record.source.digest.clone();
    checkpoint.ledger.active_digest = checkpoint.record.active.digest.clone();
    if let Some(target) = ledger_bytes {
        let existing = r10_partition_bytes(&checkpoint, "ledger");
        checkpoint
            .ledger
            .transitions
            .push(serde_json::json!({"reason":"capacity fixture","detail":"é\n\"\\transition:"}));
        let overhead = mss_u3_fixture_ledger_encoding(&checkpoint).len() as u64;
        checkpoint.ledger.transitions.last_mut().unwrap()["detail"] = serde_json::json!(format!(
            "é\n\"\\transition:{}",
            "x".repeat((target - existing - overhead) as usize)
        ));
    }
    let ledger = mss_u3_fixture_ledger_encoding(&checkpoint);
    checkpoint.record.ledger = r10_put_blob(&mut checkpoint, "ledger", ledger);
    if let Some(target) = ledger_bytes {
        assert_eq!(r10_partition_bytes(&checkpoint, "ledger"), target);
    }
    checkpoint.record.capacity.clear();
    checkpoint.bytes = serde_json::to_vec(&checkpoint.record).unwrap().into();
    checkpoint
}

fn r10_decode_checkpoint(
    checkpoint: &R10Checkpoint,
) -> Result<
    R10Checkpoint,
    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
> {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    R10Checkpoint::decode(checkpoint.bytes.to_vec(), |reference| {
        checkpoint
            .blobs
            .get(&reference.digest)
            .map(|bytes| bytes.to_vec())
            .ok_or(NativeUnavailable::InvalidReference)
    })
}

fn r10_assert_partition_charges(checkpoint: &R10Checkpoint) {
    for name in ["source", "active", "ledger", "snapshot"] {
        assert_eq!(
            checkpoint.record.capacity[&format!("{name}_bytes")],
            r10_partition_bytes(checkpoint, name),
            "R10 F3: production charges the actual serialized {name} partition"
        );
    }
    let actual_role: u64 = ["source", "active", "ledger", "snapshot"]
        .into_iter()
        .map(|name| r10_partition_bytes(checkpoint, name))
        .sum();
    let reserved = checkpoint.reservation().unwrap();
    for (name, role) in [
        ("current", &reserved.current),
        ("staging", &reserved.staging),
        ("backup", &reserved.backup),
    ] {
        assert_eq!(
            role.bytes().unwrap(),
            actual_role,
            "R10 F3: {name} reserves every actual encoded partition"
        );
        assert_eq!(
            checkpoint.record.capacity[&format!("reserved_{name}_bytes")],
            actual_role
        );
    }
    assert_eq!(
        reserved.validate().unwrap(),
        actual_role * 3
            + xai_grok_sampling_types::conversation::native_search_history::NATIVE_CONTROL_BYTES
    );
}

fn r10_seal_reader_fixture(
    checkpoint: &mut R10Checkpoint,
) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for _ in 0..8 {
        let reserved = checkpoint.reservation()?;
        let source = r10_partition_bytes(checkpoint, "source");
        let active = r10_partition_bytes(checkpoint, "active");
        let ledger = r10_partition_bytes(checkpoint, "ledger");
        assert_eq!(reserved.current.active_bytes, active);
        assert_eq!(reserved.current.ledger_bytes, ledger);
        let members = checkpoint.ledger.accounting.len()
            + checkpoint.ledger.usage.len()
            + checkpoint.ledger.observations.len()
            + checkpoint.ledger.transitions.len()
            + checkpoint.ledger.lifecycle.waiting_clients.len()
            + checkpoint.ledger.lifecycle.terminal.len()
            + checkpoint
                .ledger
                .groups
                .iter()
                .map(|group| group.duplicate_observations.len())
                .sum::<usize>()
            + mss_u3_fixture_extra_members(checkpoint);
        let capacity = std::collections::BTreeMap::from([
            ("source_bytes".into(), source),
            (
                "source_responses".into(),
                checkpoint.source.responses.len() as u64,
            ),
            (
                "source_blocks".into(),
                checkpoint.source.ordered_blocks.len() as u64,
            ),
            (
                "source_groups".into(),
                checkpoint.ledger.groups.len() as u64,
            ),
            ("active_bytes".into(), active),
            ("ledger_bytes".into(), ledger),
            ("ledger_members".into(), members as u64),
            (
                "ledger_groups".into(),
                checkpoint.ledger.groups.len() as u64,
            ),
            (
                "snapshot_bytes".into(),
                r10_partition_bytes(checkpoint, "snapshot"),
            ),
            ("terminal_active_bytes".into(), 0),
            ("terminal_ledger_bytes".into(), 0),
            (
                "control_bytes".into(),
                r10_partition_bytes(checkpoint, "checkpoint") + checkpoint.bytes.len() as u64,
            ),
            ("reserved_current_bytes".into(), reserved.current.bytes()?),
            ("reserved_staging_bytes".into(), reserved.staging.bytes()?),
            ("reserved_backup_bytes".into(), reserved.backup.bytes()?),
            ("reserved_control_bytes".into(), reserved.control_bytes),
            ("reserved_lineage_bytes".into(), reserved.validate()?),
        ]);
        if checkpoint.record.capacity == capacity {
            return checkpoint.validate();
        }
        checkpoint.record.capacity = capacity;
        checkpoint.bytes = encode_native(&checkpoint.record, NATIVE_CONTROL_BYTES)?.into();
    }
    Err(NativeUnavailable::Fidelity)
}

async fn r10_disk_partition_boundary(partition: &str) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let session = NativeHistorySession::new(&server).await;
    session.sample().await;
    let info = session.actor.session_info.clone();
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let seed = adapter
        .read_native_history(&info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let ceiling = if partition == "active" {
        NATIVE_ACTIVE_BYTES
    } else {
        NATIVE_LEDGER_BYTES
    };
    let build = |extra| {
        r10_quota_candidate(
            &seed,
            None,
            (partition == "active").then_some(ceiling + extra),
            (partition == "ledger").then_some(ceiling + extra),
        )
    };
    let mut fit = build(0);
    r10_seal_reader_fixture(&mut fit).unwrap();
    let fit = r10_decode_checkpoint(&fit).unwrap();
    r10_assert_partition_charges(&fit);
    let over = build(1);
    assert!(matches!(
        r10_decode_checkpoint(&over),
        Err(NativeUnavailable::Capacity)
    ));
    let directory = session.directory.path().join("native_history");
    let authority = std::fs::read(directory.join("authority.json")).unwrap();
    let copies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = copies.clone();
    let checked = adapter.clone().with_file_sync_probe(move || {
        observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    });
    let make_write = |checkpoint| r10_chat_state::persistence::native::NativeWrite {
        previous_generation: seed.record.generation,
        transaction: format!("r10-{partition}-boundary"),
        checkpoint: Arc::new(checkpoint),
    };
    assert_eq!(
        checked
            .persist_native_generation_and_ack(&info, make_write(over))
            .await,
        Err(NativeUnavailable::Capacity),
        "R10 F3: disk admission refuses the first extra serialized {partition} byte"
    );
    assert_eq!(copies.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(directory.join("authority.json")).unwrap(),
        authority
    );
    assert!(matches!(
        checked
            .persist_native_generation_and_ack(&info, make_write(fit))
            .await
            .unwrap(),
        r10_chat_state::persistence::native::NativeAppendAck::Applied { generation: 2, .. }
    ));
    let loaded = adapter
        .read_native_history(&info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert_eq!(r10_partition_bytes(&loaded, partition), ceiling);
    r10_assert_partition_charges(&loaded);
    adapter.load_session(&info).await.unwrap();
    adapter.load_session_without_updates(&info).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_disk_active_partition_boundary() {
    tokio::task::LocalSet::new()
        .run_until(r10_disk_partition_boundary("active"))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_disk_ledger_partition_boundary() {
    tokio::task::LocalSet::new()
        .run_until(r10_disk_partition_boundary("ledger"))
        .await;
}

fn r10_disk_control_reservation(
    directory: &std::path::Path,
    write: &r10_chat_state::persistence::native::NativeWrite,
) -> u64 {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let checkpoint = &write.checkpoint;
    let mut bytes = 0;
    let mut present = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            bytes += entry.metadata().unwrap().len();
        } else if entry.file_name() == "blobs" {
            for blob in std::fs::read_dir(entry.path()).unwrap() {
                let blob = blob.unwrap();
                let hash = blob
                    .path()
                    .file_stem()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if checkpoint
                    .blob_kinds
                    .get(&hash)
                    .is_some_and(|kind| kind == "checkpoint")
                {
                    bytes += blob.metadata().unwrap().len();
                }
                present.insert(hash);
            }
        }
    }
    for (hash, payload) in &checkpoint.blobs {
        if !present.contains(hash) && checkpoint.blob_kinds[hash] == "checkpoint" {
            bytes += payload.len() as u64;
        }
    }
    let authority = NativeGenerationAuthority {
        schema_version: checkpoint.record.schema_version,
        lineage: checkpoint.record.lineage.id.clone(),
        high_water: checkpoint.record.high_water,
        checkpoint: r10_blob_ref("checkpoint", &checkpoint.bytes),
        transaction: write.transaction.clone(),
    };
    bytes
        + checkpoint.bytes.len() as u64 * 4
        + serde_json::to_vec(&authority).unwrap().len() as u64 * 2
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_disk_three_role_reservation_boundary() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::session::storage::StorageAdapter;
            use xai_grok_sampling_types::conversation::native_search_history::*;
            let server = MockInferenceServer::start().await.unwrap();
            server.enqueue_response(
                "/v1/messages",
                native_history_script(native_history_frames()),
            );
            let session = NativeHistorySession::new(&server).await;
            session.sample().await;
            let info = session.actor.session_info.clone();
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                session.directory.path().to_path_buf(),
            );
            let seed = adapter
                .read_native_history(&info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            let snapshots = r10_snapshot_pair(&seed);
            for checkpoint in &snapshots {
                adapter
                    .persist_native_generation_and_ack(
                        &info,
                        r10_chat_state::persistence::native::NativeWrite {
                            previous_generation: checkpoint.record.generation - 1,
                            transaction: format!("r10-snapshot-{}", checkpoint.record.generation),
                            checkpoint: Arc::new(checkpoint.clone()),
                        },
                    )
                    .await
                    .unwrap();
            }
            let mut candidate = r10_quota_candidate(
                snapshots.last().unwrap(),
                Some(NATIVE_SOURCE_BYTES),
                Some(NATIVE_ACTIVE_BYTES),
                Some(NATIVE_LEDGER_BYTES),
            );
            r10_seal_reader_fixture(&mut candidate).unwrap();
            let candidate = r10_decode_checkpoint(&candidate).unwrap();
            r10_assert_partition_charges(&candidate);
            assert_eq!(
                candidate.reservation().unwrap().current.bytes().unwrap(),
                NATIVE_ROLE_BYTES
            );
            assert_eq!(
                candidate.record.capacity["reserved_lineage_bytes"],
                NATIVE_LINEAGE_BYTES
            );
            let write = r10_chat_state::persistence::native::NativeWrite {
                previous_generation: 3,
                transaction: "r10-max-roles".into(),
                checkpoint: Arc::new(candidate),
            };
            let directory = session.directory.path().join("native_history");
            let old_authority = std::fs::read(directory.join("authority.json")).unwrap();
            let occupied = r10_disk_control_reservation(&directory, &write);
            let padding = (NATIVE_CONTROL_BYTES - occupied) as usize;
            let control = serde_json::to_vec(&"x".repeat(padding - 2)).unwrap();
            assert_eq!(control.len(), padding);
            let path = directory.join("r10-control-reserve.json");
            let mut over = control.clone();
            over.push(b' ');
            std::fs::write(&path, over).unwrap();
            assert_eq!(
                r10_disk_control_reservation(&directory, &write),
                NATIVE_CONTROL_BYTES + 1
            );
            let copies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = copies.clone();
            let checked = adapter.clone().with_file_sync_probe(move || {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            });
            assert_eq!(
                checked
                    .persist_native_generation_and_ack(&info, write.clone())
                    .await,
                Err(NativeUnavailable::Capacity),
                "R10 F3: one extra physical control byte refuses before copying three maximum roles"
            );
            assert_eq!(copies.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(
                std::fs::read(directory.join("authority.json")).unwrap(),
                old_authority
            );
            std::fs::write(&path, control).unwrap();
            assert_eq!(
                r10_disk_control_reservation(&directory, &write),
                NATIVE_CONTROL_BYTES
            );
            assert!(matches!(
                checked
                    .persist_native_generation_and_ack(&info, write)
                    .await
                    .unwrap(),
                r10_chat_state::persistence::native::NativeAppendAck::Applied { generation: 4, .. }
            ));
            let loaded = adapter
                .read_native_history(&info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            r10_assert_partition_charges(&loaded);
            assert_eq!(
                loaded.record.capacity["reserved_lineage_bytes"],
                NATIVE_LINEAGE_BYTES
            );
            for (name, ceiling) in [
                ("source", NATIVE_SOURCE_BYTES),
                ("active", NATIVE_ACTIVE_BYTES),
                ("ledger", NATIVE_LEDGER_BYTES),
                ("snapshot", NATIVE_SNAPSHOT_BYTES),
            ] {
                assert_eq!(r10_partition_bytes(&loaded, name), ceiling);
            }
            for file in ["current.json", "staging.json", "backup.json"] {
                assert!(!std::fs::read(directory.join(file)).unwrap().is_empty());
            }
            adapter.load_session(&info).await.unwrap();
            adapter.load_session_without_updates(&info).await.unwrap();
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_retry_reestablishes_blob_durability() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::session::storage::StorageAdapter;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            use xai_chat_state::persistence::native::{NativeAppendAck, digest};
            use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

            let server = MockInferenceServer::start().await.unwrap();
            server.enqueue_response(
                "/v1/messages",
                native_history_script(native_history_frames()),
            );
            let session = NativeHistorySession::new(&server).await;
            session.sample().await;
            let info = session.actor.session_info.clone();
            let directory = session.directory.path().join("native_history");
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                session.directory.path().to_path_buf(),
            );
            let candidate = u2_metadata_candidate(&session).await;
            let checkpoint_blob = directory
                .join("blobs")
                .join(format!("{}.json", digest(&candidate.checkpoint.bytes)));
            assert!(!checkpoint_blob.exists());
            let new_blobs = candidate
                .checkpoint
                .blobs
                .keys()
                .filter(|hash| !directory.join("blobs").join(format!("{hash}.json")).exists())
                .count()
                + 1;
            assert!(
                new_blobs <= candidate.checkpoint.blobs.len(),
                "setup: gen 2 retains durable blobs from gen 1"
            );
            let old_authority = std::fs::read(directory.join("authority.json")).unwrap();
            let old_current = std::fs::read(directory.join("current.json")).unwrap();
            let failed = Arc::new(AtomicBool::new(false));
            let observed = failed.clone();
            let probe_path = checkpoint_blob.clone();
            let first = adapter.clone().with_parent_sync_probe(move || {
                if probe_path.exists() && !observed.swap(true, Ordering::SeqCst) {
                    return Err(std::io::Error::other(
                        "last new blob renamed before directory sync",
                    ));
                }
                Ok(())
            });
            assert_eq!(
                first
                    .persist_native_generation_and_ack(&info, candidate.clone())
                    .await,
                Err(NativeUnavailable::Persistence)
            );
            assert!(failed.load(Ordering::SeqCst));
            assert_eq!(
                std::fs::read(&checkpoint_blob).unwrap(),
                candidate.checkpoint.bytes.as_ref()
            );
            assert_eq!(
                std::fs::read(directory.join("authority.json")).unwrap(),
                old_authority
            );
            assert_eq!(
                std::fs::read(directory.join("current.json")).unwrap(),
                old_current
            );
            assert!(candidate.checkpoint.blobs.keys().all(|hash| {
                directory
                    .join("blobs")
                    .join(format!("{hash}.json"))
                    .exists()
            }));

            // Gen 1's blobs are already durable in `native_durable`; only the un-durable
            // `checkpoint_blob` (whose directory barrier failed in `first`) crosses a blob
            // file/directory barrier on retry (barrier #2, right after `backup.json`).
            let reused_checkpoint_barrier = 2;
            for fault in ["file", "directory"] {
                let files = Arc::new(AtomicUsize::new(0));
                let parents = Arc::new(AtomicUsize::new(0));
                let file_count = files.clone();
                let parent_count = parents.clone();
                let retry = adapter
                    .clone()
                    .with_file_sync_probe(move || {
                        let at = file_count.fetch_add(1, Ordering::SeqCst) + 1;
                        if fault == "file" && at == reused_checkpoint_barrier {
                            return Err(std::io::Error::other(
                                "reused checkpoint file barrier refused",
                            ));
                        }
                        Ok(())
                    })
                    .with_parent_sync_probe(move || {
                        let at = parent_count.fetch_add(1, Ordering::SeqCst) + 1;
                        if fault == "directory" && at == reused_checkpoint_barrier {
                            return Err(std::io::Error::other(
                                "reused checkpoint directory barrier refused",
                            ));
                        }
                        Ok(())
                    });
                assert_eq!(
                    retry
                        .persist_native_generation_and_ack(&info, candidate.clone())
                        .await,
                    Err(NativeUnavailable::Persistence),
                    "R10 F1: reused blob {fault} durability must be confirmed before Applied"
                );
                assert_eq!(
                    std::fs::read(directory.join("authority.json")).unwrap(),
                    old_authority
                );
                assert_eq!(
                    std::fs::read(directory.join("current.json")).unwrap(),
                    old_current
                );
                assert_eq!(
                    adapter
                        .read_native_history(&info)
                        .await
                        .unwrap()
                        .checkpoint
                        .unwrap()
                        .record
                        .generation,
                    1
                );
            }

            let files = Arc::new(AtomicUsize::new(0));
            let parents = Arc::new(AtomicUsize::new(0));
            let file_count = files.clone();
            let parent_count = parents.clone();
            let retry = adapter
                .clone()
                .with_file_sync_probe(move || {
                    file_count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .with_parent_sync_probe(move || {
                    parent_count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
            let acknowledgement = retry
                .persist_native_generation_and_ack(&info, candidate.clone())
                .await
                .unwrap();
            assert_eq!(
                acknowledgement,
                NativeAppendAck::Applied {
                    generation: 2,
                    digest: digest(&candidate.checkpoint.bytes)
                }
            );
            // `new_blobs + 4` file barriers: backup.json + each un-durable gen-2 blob +
            // staging.json + authority.json + current.json (gen 1's durable blobs are reused).
            assert_eq!(
                files.load(Ordering::SeqCst),
                new_blobs + 4,
                "R10 F1: every un-durable reused blob file crosses a barrier while durable blobs are reused"
            );
            // 5 directory barriers: backup.json + 1 batched blobs/ + staging.json + authority.json + current.json.
            assert_eq!(
                parents.load(Ordering::SeqCst),
                5,
                "R10 F1: un-durable reused blobs cross a batched directory barrier before Applied"
            );
            let loaded = adapter
                .read_native_history(&info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            assert_eq!(loaded.bytes, candidate.checkpoint.bytes);
            assert_eq!(loaded.record.generation, 2);
        })
        .await;
}

#[derive(Clone, Copy, Debug)]
enum NativeHistoryRewrite {
    Compaction,
    Rewind,
}

async fn native_history_rewrite_survives_reload(rewrite: NativeHistoryRewrite) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let session = NativeHistorySession::new(&server).await;
    session.actor.chat_state_handle.replace_conversation(vec![
        ConversationItem::system("native-history rewrite fixture"),
        ConversationItem::user("<user_info>rewrite fixture</user_info>"),
    ]);
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("earlier prompt retained by rewind"))
        .await;
    session.actor.chat_state_handle.increment_prompt_index();
    session.sample().await;
    session.actor.chat_state_handle.increment_prompt_index();
    assert_eq!(session.actor.chat_state_handle.get_prompt_index().await, 2);
    assert_eq!(server.messages_request_count(), 1);
    let info = session.actor.session_info.clone();
    let directory = session.directory.path().join("native_history");
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let checkpoint = adapter
        .read_native_history(&info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert_eq!(checkpoint.source.responses.len(), 1);
    let authority = std::fs::read(directory.join("authority.json")).unwrap();
    let current = std::fs::read(directory.join("current.json")).unwrap();
    let retained: Vec<_> = std::fs::read_dir(directory.join("blobs"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let before = session.actor.chat_state_handle.get_conversation().await;
    let live_before = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap();
    assert_eq!(live_before.checkpoint.unwrap().bytes, checkpoint.bytes);
    let rewritten = match rewrite {
        NativeHistoryRewrite::Compaction => {
            let items = vec![ConversationItem::user("compacted ordinary summary")];
            session
                .actor
                .chat_state_handle
                .replace_conversation_for_compaction(items.clone());
            items
        }
        NativeHistoryRewrite::Rewind => {
            let sampled_user = before
                .iter()
                .enumerate()
                .filter(|(_, item)| matches!(item, ConversationItem::User(_)))
                .nth(2)
                .unwrap()
                .0;
            assert!(!crate::session::persistence::session_dir(&info).exists());
            let result = session
                .actor
                .handle_rewind(crate::session::RewindRequest {
                    target_prompt_index: 1,
                    force: true,
                    mode: crate::session::RewindMode::ConversationOnly,
                })
                .await
                .unwrap();
            assert!(
                result.success,
                "ordinary shell rewind must succeed: {result:?}"
            );
            assert_eq!(session.actor.chat_state_handle.get_prompt_index().await, 1);
            before[..sampled_user].to_vec()
        }
    };
    let actual = session.actor.chat_state_handle.get_conversation().await;
    assert_eq!(
        serde_json::to_value(&actual).unwrap(),
        serde_json::to_value(&rewritten).unwrap()
    );
    assert_eq!(
        checkpoint.matches_history(&actual),
        Err(NativeUnavailable::StaleHistory)
    );
    // formal ruling (lab 677c222, AnchorRoute FreshLandsCompound): over a fresh anchored
    // checkpoint the rewrite is the first compound, the only outcome.
    let live = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap_or_else(|error| panic!("R13 F1: the {rewrite:?} must land as the first compound; live read error={error:?}"))
        .checkpoint
        .unwrap();
    kpw_assert_first_compound(&format!("R13 F1 {rewrite:?}"), &directory, &checkpoint, &before, &actual, &live);
    assert_eq!(
        serde_json::to_value(session.actor.chat_state_handle.get_conversation().await).unwrap(),
        serde_json::to_value(&rewritten).unwrap(),
        "R13 F1: the compound must not change ordinary history"
    );
    let capture = session
        .actor
        .chat_state_handle
        .begin_native_capture(info.id.to_string(), "live-after-rewrite".into(), 2)
        .await;
    assert!(capture.is_ok(), "R13 F1: capture is allowed after the first compound: {:?}", capture.err());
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
    let history_bytes = std::fs::read(session.directory.path().join("chat_history.jsonl")).unwrap();
    assert!(!history_bytes.is_empty());
    let reopened = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let full = reopened.load_session(&info).await;
    let light = reopened.load_session_without_updates(&info).await;
    assert!(
        full.is_ok() && light.is_ok(),
        "R12 F1: legitimate {rewrite:?} must reopen ordinary history through full and light loaders; full={:?}, light={:?}",
        full.as_ref().err(),
        light.as_ref().err()
    );
    let full = full.unwrap();
    let light = light.unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&rewritten).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&light.chat_history).unwrap(),
        serde_json::to_value(&rewritten).unwrap()
    );
    assert_eq!(
        reopened.read_native_history(&info).await.unwrap().checkpoint.unwrap().bytes,
        live.bytes,
        "R13 F1: the reopened reader sees the first compound"
    );

    let sampling = session
        .actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .unwrap();
    let (event_tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let cancel = tokio_util::sync::CancellationToken::new();
    let restored = xai_chat_state::ChatStateActor::spawn(
        full.chat_history,
        sampling,
        Box::new(
            crate::session::chat_persistence::ChannelChatPersistence::new(
                session.persistence.tx.clone(),
            ),
        ),
        event_tx,
        cancel.clone(),
    );
    assert_eq!(
        restored.read_native_history().await.unwrap().checkpoint.unwrap().bytes,
        live.bytes
    );
    assert_eq!(
        serde_json::to_value(restored.get_conversation().await).unwrap(),
        serde_json::to_value(&rewritten).unwrap()
    );
    let capture = restored
        .begin_native_capture(info.id.to_string(), "after-rewrite".into(), 1)
        .await;
    assert!(capture.is_ok(), "R13 F1: a restored actor may capture after the first compound: {:?}", capture.err());
    cancel.cancel();

    assert_ne!(
        std::fs::read(directory.join("authority.json")).unwrap(),
        authority,
        "R13 F1: the first compound replaced the legacy head"
    );
    let _ = (&current, NativeUnavailable::StaleHistory);
    assert_eq!(
        std::fs::read(session.directory.path().join("chat_history.jsonl")).unwrap(),
        history_bytes
    );
    for (path, bytes) in retained {
        assert_eq!(
            std::fs::read(path).unwrap(),
            bytes,
            "R12 F1: retained source is immutable after rewrite/reopen"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_compaction_reopens_ordinary_history() {
    tokio::task::LocalSet::new()
        .run_until(native_history_rewrite_survives_reload(
            NativeHistoryRewrite::Compaction,
        ))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_rewind_reopens_ordinary_history() {
    tokio::task::LocalSet::new()
        .run_until(native_history_rewrite_survives_reload(
            NativeHistoryRewrite::Rewind,
        ))
        .await;
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn native_history_failed_retry_disk_observations() {
    let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::session::storage::StorageAdapter;

            let frames = native_history_frames();
            let terminal = frames.iter().position(|frame| frame["type"] == "message_delta").unwrap();
            let mut failed = frames[..terminal].to_vec();
            failed.push(json!({"type":"error","error":{
                "type":"invalid_request_error","message":"native fixture stream failed"}
            }));
            let first_usage = frames[0]["message"]["usage"].clone();
            let mut second_usage = first_usage.clone();
            second_usage.as_object_mut().unwrap().extend(
                frames[terminal]["usage"].as_object().unwrap().clone(),
            );
            let ordinary = native_untracked_output(frames.clone()).await;
            let server = MockInferenceServer::start().await.unwrap();
            server.enqueue_response("/v1/messages", native_history_script(failed));
            server.enqueue_response("/v1/messages", native_history_script(frames));
            let session = NativeHistorySession::with_retries(&server, 2).await;
            let outcome = tokio::time::timeout(NATIVE_TIMEOUT, session.sample_outcome()).await.unwrap().unwrap();
            let SamplerTurnOutcome::Response(response, metrics) = outcome else {
                panic!("the second real HTTP response must complete normally");
            };
            assert_eq!(native_response_observation(&response), ordinary);
            session.actor.record_response_token_usage(&response, Some(metrics.time_to_last_byte_ms));
            session.actor.record_response_items(response.items, response.usage.is_some()).await;
            session.actor.chat_state_handle.get_conversation().await;
            let (respond_to, ack) = tokio::sync::oneshot::channel();
            session.persistence.tx.send(PersistenceMsg::FlushAndAck { respond_to }).unwrap();
            tokio::time::timeout(NATIVE_TIMEOUT, ack).await.unwrap().unwrap().unwrap();
            assert_eq!(server.messages_request_count(), 2);
            {
                let observed = session.observed.lock().unwrap();
                assert_eq!(observed.iter().filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Retrying { .. })).count(), 1);
                assert_eq!(observed.iter().filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Completed { .. })).count(), 1);
                assert!(!observed.iter().any(|event| matches!(event, xai_grok_sampler::SamplingEvent::Failed { .. })));
            }
            let info = session.actor.session_info.clone();
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
            let full = adapter.load_session(&info).await.unwrap();
            let light = adapter.load_session_without_updates(&info).await.unwrap();
            assert_eq!(serde_json::to_value(&full.chat_history).unwrap(), serde_json::to_value(&light.chat_history).unwrap());
            let root: Value = serde_json::from_slice(&std::fs::read(session.directory.path().join("native_history/current.json")).unwrap()).unwrap();
            let source = native_blob(session.directory.path(), &root["source"]);
            let active = native_blob(session.directory.path(), &root["active"]);
            let ledger = native_blob(session.directory.path(), &root["ledger"]);
            let responses = source["responses"].as_array().unwrap();
            let usage = ledger["usage"].as_array().unwrap();
            assert_eq!(responses.len(), 2, "R12 F2: failed-attempt disk/retry source record must survive");
            assert_eq!(usage.len(), 2, "R12 F2: failed-attempt observed usage must survive retry and reload");
            assert!(
                responses[0]["status"].get("PartialTerminal").is_some() && responses[0]["stream_complete"] == false,
                "R12 F2: independent reload must reject replay-ready status for the partial occurrence"
            );
            assert_eq!(responses[1]["status"], "Accepted");
            assert_eq!(responses[1]["stream_complete"], true);
            assert_ne!(responses[0]["occurrence"], responses[1]["occurrence"]);
            assert_eq!(responses[0]["provider_response_id"], responses[1]["provider_response_id"]);
            assert!(active["view_links"].as_array().unwrap().iter().all(|link| link["source"]["response"] != responses[0]["occurrence"]));
            assert_eq!(usage[0]["observed"], first_usage, "R12 F2: independent reload must preserve SSE usage presence and categories");
            assert_eq!(usage[1]["observed"], second_usage, "R12 F2: retry usage snapshots replace rather than double-charge categories");
            for (index, entry) in usage.iter().enumerate() {
                assert_eq!(entry["attempt"], index + 1);
                assert_eq!(entry["http_dispatches"], 1);
            }
            let native = adapter.read_native_history(&info).await.unwrap().checkpoint.unwrap();
            assert_eq!(native.record.generation, root["generation"].as_u64().unwrap());
        })
        .await;
}

async fn r14_flush_native_session(session: &NativeHistorySession) {
    session.actor.chat_state_handle.get_conversation().await;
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

async fn r14_response_rewrite_invalidates_views(strip: bool) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let session = NativeHistorySession::new(&server).await;
    session.sample().await;
    let info = session.actor.session_info.clone();
    let directory = session.directory.path().join("native_history");
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let checkpoint = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let count = checkpoint.record.history_boundary.items as usize;
    let authority = std::fs::read(directory.join("authority.json")).unwrap();
    let current = std::fs::read(directory.join("current.json")).unwrap();
    let blobs: Vec<_> = std::fs::read_dir(directory.join("blobs"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("unrelated ordinary suffix"))
        .await;
    r14_flush_native_session(&session).await;
    let before = session.actor.chat_state_handle.get_conversation().await;
    assert_eq!(
        session
            .actor
            .chat_state_handle
            .read_native_history()
            .await
            .unwrap()
            .checkpoint
            .unwrap()
            .bytes,
        checkpoint.bytes
    );
    assert_eq!(
        adapter
            .read_native_history(&info)
            .await
            .unwrap()
            .checkpoint
            .unwrap()
            .bytes,
        checkpoint.bytes
    );
    let mut expected = before.clone();
    if strip {
        let reasoning = expected
            .iter()
            .position(|item| matches!(item, ConversationItem::Reasoning(_)))
            .unwrap();
        assert!(
            reasoning >= count,
            "the strip is confined to the captured response"
        );
        expected.remove(reasoning);
        assert!(matches!(
            session
                .actor
                .chat_state_handle
                .strip_model_bound_history()
                .await,
            xai_chat_state::StripOutcome::Applied { stripped: 1 }
        ));
    } else {
        let assistant = expected
            .iter_mut()
            .enumerate()
            .find_map(|(index, item)| match item {
                ConversationItem::Assistant(assistant) if index >= count => Some(assistant),
                _ => None,
            })
            .unwrap();
        assistant.content = Arc::from("changed captured assistant bytes");
        session
            .actor
            .chat_state_handle
            .replace_conversation_for_compaction(expected.clone());
    }
    r14_flush_native_session(&session).await;
    let actual = session.actor.chat_state_handle.get_conversation().await;
    assert_eq!(
        serde_json::to_value(&actual).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&actual[..count]).unwrap(),
        serde_json::to_value(&before[..count]).unwrap()
    );
    let live = session.actor.chat_state_handle.read_native_history().await;
    // formal ruling (lab 677c222) and the strip addendum (lab 76b4b59, StripRoute.tla): the strip
    // and the rewrite are both rewrite intents through the settle; over a fresh anchored
    // checkpoint each one is the first compound. Stale is not an accepted outcome for either leg.
    let leg = if strip { "R14 A strip" } else { "R14 A rewrite" };
    let compound = {
        let live = live
            .unwrap_or_else(|error| panic!("{leg}: must land as the first compound; error={error:?}"))
            .checkpoint
            .unwrap();
        kpw_assert_first_compound(leg, &directory, &checkpoint, &before, &actual, &live);
        Some(live)
    };
    let full = adapter.load_session(&info).await.unwrap();
    let light = adapter.load_session_without_updates(&info).await.unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&light.chat_history).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    let reopened = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    match &compound {
        None => assert!(
            matches!(
                reopened.read_native_history(&info).await,
                Err(NativeUnavailable::StaleHistory)
            ),
            "R14 A: the reopened native reader must reject the same stale response view"
        ),
        Some(live) => assert_eq!(
            reopened.read_native_history(&info).await.unwrap().checkpoint.unwrap().bytes,
            live.bytes,
            "R14 A: the reopened native reader sees the first compound"
        ),
    }
    let sampling = session
        .actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .unwrap();
    let (event_tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let cancel = tokio_util::sync::CancellationToken::new();
    let restored = xai_chat_state::ChatStateActor::spawn(
        full.chat_history,
        sampling,
        Box::new(
            crate::session::chat_persistence::ChannelChatPersistence::new(
                session.persistence.tx.clone(),
            ),
        ),
        event_tx,
        cancel.clone(),
    );
    match &compound {
        None => assert!(matches!(
            restored.read_native_history().await,
            Err(NativeUnavailable::StaleHistory)
        )),
        Some(live) => assert_eq!(
            restored.read_native_history().await.unwrap().checkpoint.unwrap().bytes,
            live.bytes
        ),
    }
    assert_eq!(
        serde_json::to_value(restored.get_conversation().await).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    cancel.cancel();
    if compound.is_none() {
        assert_eq!(
            std::fs::read(directory.join("authority.json")).unwrap(),
            authority
        );
        assert_eq!(
            std::fs::read(directory.join("current.json")).unwrap(),
            current
        );
    } else {
        assert_ne!(
            std::fs::read(directory.join("authority.json")).unwrap(),
            authority,
            "R14 A: the first compound replaced the legacy head"
        );
    }
    for (path, bytes) in blobs {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    assert_eq!(server.messages_request_count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_response_strip_invalidates_live_and_disk_views() {
    tokio::task::LocalSet::new()
        .run_until(r14_response_rewrite_invalidates_views(true))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_response_rewrite_invalidates_item_digest() {
    tokio::task::LocalSet::new()
        .run_until(r14_response_rewrite_invalidates_views(false))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_uncommitted_response_has_no_active_view() {
    tokio::task::LocalSet::new().run_until(async {
        use crate::session::storage::StorageAdapter;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        use sha2::{Digest, Sha256};
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
        let session = NativeHistorySession::new(&server).await;
        let outcome = session.sample_outcome().await.unwrap();
        let SamplerTurnOutcome::Response(response, metrics) = outcome else { panic!("real response expected") };
        let info = session.actor.session_info.clone();
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
        let live = session.actor.chat_state_handle.read_native_history().await;
        assert!(matches!(live, Err(NativeUnavailable::StaleHistory)),
            "R14 A: source acknowledgement is not an active view before the actual response commit; error={:?}", live.as_ref().err());
        assert!(matches!(adapter.read_native_history(&info).await, Err(NativeUnavailable::StaleHistory)));
        assert!(adapter.load_session(&info).await.is_ok());
        session.actor.record_response_token_usage(&response, Some(metrics.time_to_last_byte_ms));
        session.actor.record_response_items(response.items, response.usage.is_some()).await;
        r14_flush_native_session(&session).await;
        let live = session.actor.chat_state_handle.read_native_history().await.unwrap().checkpoint.unwrap();
        assert_eq!(adapter.read_native_history(&info).await.unwrap().checkpoint.unwrap().bytes, live.bytes);
        let full = adapter.load_session(&info).await.unwrap();
        let record: Value = serde_json::from_slice(&std::fs::read(session.directory.path().join("native_history/current.json")).unwrap()).unwrap();
        let active = native_blob(session.directory.path(), &record["active"]);
        for link in active["view_links"].as_array().unwrap() {
            let index = link["view_item"].as_u64().unwrap() as usize;
            let bytes = serde_json::to_vec(&std::slice::from_ref(&full.chat_history[index])).unwrap();
            assert_eq!(link["view_digest"], format!("{:x}", Sha256::digest(bytes)),
                "R14 A: each acknowledged link binds the independently serialized committed item");
        }
    }).await;
}

struct R14FirstWrite {
    _source: NativeHistorySession,
    target: tempfile::TempDir,
    info: crate::session::info::Info,
    adapter: crate::session::storage::JsonlStorageAdapter,
    write: xai_chat_state::persistence::native::NativeWrite,
    history: Vec<ConversationItem>,
}

async fn r14_first_write_fixture() -> R14FirstWrite {
    use crate::session::storage::{SessionUpdate, StorageAdapter};
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let source = NativeHistorySession::new(&server).await;
    source.sample().await;
    let info = source.actor.session_info.clone();
    let checkpoint = source
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let history = source.actor.chat_state_handle.get_conversation().await;
    let target = tempfile::tempdir().unwrap();
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        target.path().to_path_buf(),
    );
    adapter
        .init_session(&info, acp::ModelId::new("test"))
        .await
        .unwrap();
    adapter.replace_chat_history(&info, &history).await.unwrap();
    for update in [
        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
            acp::TextContent::new("rebuild ordinary user"),
        ))),
        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
            acp::TextContent::new("rebuild ordinary assistant"),
        ))),
    ] {
        adapter
            .append_update(
                &info,
                &SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
                    info.id.clone(),
                    update,
                ))),
            )
            .await
            .unwrap();
    }
    assert!(
        adapter
            .read_native_history(&info)
            .await
            .unwrap()
            .checkpoint
            .is_none()
    );
    R14FirstWrite {
        _source: source,
        target,
        info,
        adapter,
        write: xai_chat_state::persistence::native::NativeWrite {
            previous_generation: 0,
            transaction: "r14-first-real-capture".into(),
            checkpoint,
        },
        history,
    }
}

#[derive(Clone, Copy, Debug)]
enum R14FirstFault {
    Blob,
    FileSync,
    DirectorySync,
    StaleHistory,
}

async fn r14_first_failure_recovers(fault: R14FirstFault) {
    use crate::session::storage::StorageAdapter;
    use std::sync::atomic::{AtomicBool, Ordering};
    use xai_chat_state::persistence::native::{NativeAppendAck, digest};
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let fixture = r14_first_write_fixture().await;
    let R14FirstWrite {
        target,
        info,
        adapter,
        write,
        history,
        ..
    } = &fixture;
    let directory = target.path().join("native_history");
    let chat = target.path().join("chat_history.jsonl");
    let fired = Arc::new(AtomicBool::new(false));
    let probe_fired = fired.clone();
    let faulted = match fault {
        R14FirstFault::Blob => {
            std::fs::create_dir(&directory).unwrap();
            std::fs::write(directory.join("blobs"), b"first blob directory obstruction").unwrap();
            adapter.clone()
        }
        R14FirstFault::FileSync => adapter.clone().with_file_sync_probe(move || {
            probe_fired.store(true, Ordering::SeqCst);
            Err(std::io::Error::other("R14 injected first blob file sync"))
        }),
        R14FirstFault::DirectorySync => adapter.clone().with_parent_sync_probe(move || {
            probe_fired.store(true, Ordering::SeqCst);
            Err(std::io::Error::other(
                "R14 injected first blob directory sync",
            ))
        }),
        R14FirstFault::StaleHistory => {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&chat)
                .unwrap();
            file.write_all(b"{torn ordinary history\n").unwrap();
            adapter.clone()
        }
    };
    let first = faulted
        .persist_native_generation_and_ack(info, write.clone())
        .await;
    assert!(
        first.is_err(),
        "first {fault:?} must not acknowledge a native generation"
    );
    if matches!(
        fault,
        R14FirstFault::FileSync | R14FirstFault::DirectorySync
    ) {
        assert!(
            fired.load(Ordering::SeqCst),
            "the first blob durability fault must fire"
        );
    }
    assert!(directory.join("transaction.lock").exists());
    assert!(!directory.join("authority.json").exists());
    assert!(!directory.join("current.json").exists());
    let reopened = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        target.path().to_path_buf(),
    );
    let full = reopened.load_session(info).await;
    let light = reopened.load_session_without_updates(info).await;
    assert!(
        full.is_ok() && light.is_ok(),
        "R14 B: unpublished first {fault:?} must not poison ordinary full/light loading; full={:?}, light={:?}",
        full.as_ref().err(),
        light.as_ref().err()
    );
    assert_eq!(
        serde_json::to_value(full.unwrap().chat_history).unwrap(),
        serde_json::to_value(history).unwrap()
    );
    assert_eq!(
        serde_json::to_value(light.unwrap().chat_history).unwrap(),
        serde_json::to_value(history).unwrap()
    );
    assert!(
        reopened
            .read_native_history(info)
            .await
            .unwrap()
            .checkpoint
            .is_none()
    );
    assert_eq!(
        first,
        Err(if matches!(fault, R14FirstFault::StaleHistory) {
            NativeUnavailable::StaleHistory
        } else {
            NativeUnavailable::Persistence
        })
    );

    std::fs::rename(
        &chat,
        target.path().join("unpublished-ordinary-history.jsonl"),
    )
    .unwrap();
    let rebuilt = reopened.load_session(info).await;
    assert!(
        rebuilt.is_ok(),
        "R14 B: an unpublished first transaction must not block ordinary ACP reconstruction: {:?}",
        rebuilt.as_ref().err()
    );
    assert!(!rebuilt.unwrap().chat_history.is_empty());
    assert!(
        !reopened
            .load_session_without_updates(info)
            .await
            .unwrap()
            .chat_history
            .is_empty()
    );
    assert!(
        reopened
            .read_native_history(info)
            .await
            .unwrap()
            .checkpoint
            .is_none()
    );
    assert!(
        !directory.join("authority.json").exists(),
        "ordinary reconstruction cannot manufacture native authority"
    );
    adapter.replace_chat_history(info, history).await.unwrap();
    if matches!(fault, R14FirstFault::Blob) {
        std::fs::rename(
            directory.join("blobs"),
            target.path().join("preserved-blob-obstruction"),
        )
        .unwrap();
    }
    let retried = adapter
        .persist_native_generation_and_ack(info, write.clone())
        .await;
    assert_eq!(
        retried,
        Ok(NativeAppendAck::Applied {
            generation: 1,
            digest: digest(&write.checkpoint.bytes)
        }),
        "R14 B: same-transaction retry must recover unpublished first {fault:?}"
    );
    let native = reopened
        .read_native_history(info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert_eq!(native.bytes, write.checkpoint.bytes);
    assert_eq!(native.ledger.observations.len(), 1);
    let authority: Value =
        serde_json::from_slice(&std::fs::read(directory.join("authority.json")).unwrap()).unwrap();
    assert_eq!(authority["high_water"], 1);
    assert_eq!(authority["transaction"], write.transaction);
    assert_eq!(
        serde_json::to_value(reopened.load_session(info).await.unwrap().chat_history).unwrap(),
        serde_json::to_value(history).unwrap()
    );
    assert_eq!(
        serde_json::to_value(
            reopened
                .load_session_without_updates(info)
                .await
                .unwrap()
                .chat_history
        )
        .unwrap(),
        serde_json::to_value(history).unwrap()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_first_blob_failure_recovers() {
    tokio::task::LocalSet::new()
        .run_until(r14_first_failure_recovers(R14FirstFault::Blob))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_first_file_sync_failure_recovers() {
    tokio::task::LocalSet::new()
        .run_until(r14_first_failure_recovers(R14FirstFault::FileSync))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_first_directory_sync_failure_recovers() {
    tokio::task::LocalSet::new()
        .run_until(r14_first_failure_recovers(R14FirstFault::DirectorySync))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_first_stale_history_preserves_ordinary_load() {
    tokio::task::LocalSet::new()
        .run_until(r14_first_failure_recovers(R14FirstFault::StaleHistory))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_first_published_authority_cannot_be_forgotten() {
    tokio::task::LocalSet::new().run_until(async {
        use crate::session::storage::StorageAdapter;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let fixture = r14_first_write_fixture().await;
        let R14FirstWrite { target, info, adapter, write, .. } = &fixture;
        adapter.persist_native_generation_and_ack(info, write.clone()).await.unwrap();
        let directory = target.path().join("native_history");
        assert!(!directory.join("backup.json").exists());
        for name in ["authority.json", "current.json"] {
            std::fs::rename(directory.join(name), target.path().join(format!("preserved-{name}"))).unwrap();
        }
        let chat = target.path().join("chat_history.jsonl");
        std::fs::rename(&chat, target.path().join("published-ordinary-history.jsonl")).unwrap();
        let native = adapter.read_native_history(info).await;
        assert!(matches!(native, Err(NativeUnavailable::InvalidReference)),
            "R14 B: loss of first published authority must remain unavailable, never legacy; error={:?}", native.as_ref().err());
        assert!(adapter.load_session(info).await.is_err());
        assert!(adapter.load_session_without_updates(info).await.is_err());
        assert!(!chat.exists(), "N17: established native history must never be rebuilt from ACP updates");
        assert!(adapter.persist_native_generation_and_ack(info, write.clone()).await.is_err(),
            "first generation must not reset established authority");
    }).await;
}

async fn r14_capture_with_reserved_allowance(
    precharged: u64,
) -> (
    Value,
    Vec<xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence>,
    u64,
) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let config = xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_retries: Some(0),
        max_completion_tokens: Some(4096),
        ..Default::default()
    };
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let sampler = xai_grok_sampler::SamplerActor::spawn(
        config.clone(),
        xai_grok_sampler::RetryPolicy {
            max_retries: 0,
            ..Default::default()
        },
        events,
    );
    let request_id = xai_grok_sampler::RequestId::random();
    let lease = NativeCaptureLease::issue(
        "r14-cap".into(),
        request_id.as_str().into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    lease.reserve(precharged).unwrap();
    let result = tokio::time::timeout(
        NATIVE_TIMEOUT,
        sampler.submit_and_collect_with_native_capture(
            request_id,
            xai_grok_sampling_types::ConversationRequest {
                items: vec![ConversationItem::user("find the account")],
                ..Default::default()
            },
            config,
            lease.clone(),
        ),
    )
    .await
    .unwrap();
    let (response, _) = result
        .result
        .expect("digest reservation cannot change ordinary completion");
    let mut captured = Vec::new();
    let mut completed = 0;
    loop {
        let event = tokio::time::timeout(NATIVE_TIMEOUT, received.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                evidence: NativeEvidenceEvent::Attempt(attempt),
                ..
            } => captured.push(attempt.as_ref().clone()),
            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                evidence: NativeEvidenceEvent::End,
                ..
            } => break,
            xai_grok_sampler::SamplingEvent::Completed { .. } => completed += 1,
            xai_grok_sampler::SamplingEvent::Failed { .. }
            | xai_grok_sampler::SamplingEvent::Retrying { .. } => {
                panic!("passive digest capacity cannot fail or retry ordinary sampling")
            }
            _ => {}
        }
    }
    assert_eq!(completed, 1);
    assert_eq!(server.messages_request_count(), 1);
    (
        native_response_observation(&response),
        captured,
        lease.charged().unwrap() - precharged,
    )
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_view_digest_capacity_preserves_partial_evidence() {
    tokio::task::LocalSet::new().run_until(async {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let ordinary = native_untracked_output(native_history_frames()).await;
        let (baseline_output, baseline, charged) = r14_capture_with_reserved_allowance(0).await;
        assert_eq!(baseline_output, ordinary);
        assert_eq!(baseline.len(), 1);
        assert_eq!(baseline[0].status, NativeResponseStatus::Accepted);
        assert!(!baseline[0].view_digests.is_empty());
        assert!(charged > 1 && charged < NATIVE_SOURCE_BYTES);
        for (remaining, fits) in [(charged, true), (charged - 1, false)] {
            let (output, captured, _) = r14_capture_with_reserved_allowance(NATIVE_SOURCE_BYTES - remaining).await;
            assert_eq!(output, ordinary);
            assert_eq!(captured.len(), 1,
                "R14 A capacity: digest first-refusal must preserve the admitted attempt rather than drop it");
            assert_eq!(captured[0].blocks.len(), baseline[0].blocks.len());
            assert_eq!(serde_json::to_value(&captured[0].blocks).unwrap(), serde_json::to_value(&baseline[0].blocks).unwrap());
            assert_eq!(captured[0].usage, baseline[0].usage);
            assert_eq!(captured[0].http_dispatches, 1);
            assert!(captured[0].admitted && captured[0].response_started && captured[0].stream_complete);
            if fits {
                assert_eq!(captured[0].status, NativeResponseStatus::Accepted);
                assert_eq!(captured[0].view_digests, baseline[0].view_digests);
            } else {
                assert_eq!(captured[0].status, NativeResponseStatus::PartialTerminal(NativeUnavailable::Capacity));
                assert!(captured[0].view_digests.is_empty());
            }
        }
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_affinity_pin_preserves_views_until_rewrite() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::session::storage::StorageAdapter;
            use sha2::{Digest, Sha256};
            use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

            const PIN: &str = "history-s0-r15-affinity";
            for strip in [true, false] {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(native_history_frames()),
                );
                let session = NativeHistorySession::new(&server).await;
                let mut sampling = session.actor.chat_state_handle.get_sampling_config().await.unwrap();
                sampling.extra_headers.insert(
                    xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER.into(),
                    PIN.into(),
                );
                session.actor.chat_state_handle.update_sampling_config(sampling.clone());
                session.sample().await;
                let requests = server.requests();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].path, "/v1/messages");
                assert_eq!(
                    requests[0].header(xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER),
                    Some(PIN),
                );
                let info = session.actor.session_info.clone();
                let reopened = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                    session.directory.path().to_path_buf(),
                );
                let full = reopened.load_session(&info).await.unwrap();
                let light = reopened.load_session_without_updates(&info).await.unwrap();
                assert_eq!(
                    serde_json::to_value(&full.chat_history).unwrap(),
                    serde_json::to_value(&light.chat_history).unwrap(),
                );
                let reasoning = full.chat_history.iter().find_map(|item| match item {
                    ConversationItem::Reasoning(reasoning) => Some(reasoning),
                    _ => None,
                }).unwrap();
                assert_eq!(reasoning.mint_tag.as_deref(), Some(PIN));
                assert!(full.chat_history.iter().any(|item| matches!(item, ConversationItem::Discovery { .. })));
                let live = session.actor.chat_state_handle.read_native_history().await;
                let disk = reopened.read_native_history(&info).await;
                assert!(
                    live.is_ok() && disk.is_ok(),
                    "R15 F1: an untouched pinned response must retain live and reopened native views; live={:?}, disk={:?}",
                    live.as_ref().err(), disk.as_ref().err(),
                );
                let checkpoint = live.unwrap().checkpoint.unwrap();
                assert_eq!(disk.unwrap().checkpoint.unwrap().bytes, checkpoint.bytes);
                let boundary = checkpoint.record.history_boundary.items as usize;
                let directory = session.directory.path().join("native_history");
                let authority = std::fs::read(directory.join("authority.json")).unwrap();
                let current = std::fs::read(directory.join("current.json")).unwrap();
                let record: Value = serde_json::from_slice(&current).unwrap();
                let active = native_blob(session.directory.path(), &record["active"]);
                let source = native_blob(session.directory.path(), &record["source"]);
                assert_eq!(source["responses"][0]["status"], "Accepted");
                let raw_thinking = native_blob(session.directory.path(), &source["ordered_blocks"][1]["block"]);
                assert_eq!(raw_thinking, json!({"type":"thinking","thinking":"step by step","signature":"signed"}));
                for link in active["view_links"].as_array().unwrap() {
                    let index = link["view_item"].as_u64().unwrap() as usize;
                    let bytes = serde_json::to_vec(&std::slice::from_ref(&full.chat_history[index])).unwrap();
                    assert_eq!(link["view_digest"], format!("{:x}", Sha256::digest(bytes)),
                        "R15 F1: native view digests bind the post-stamp stored items");
                }
                let blobs: Vec<_> = std::fs::read_dir(directory.join("blobs")).unwrap()
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        let bytes = std::fs::read(&path).unwrap();
                        (path, bytes)
                    }).collect();
                let (event_tx, _events) = tokio::sync::mpsc::unbounded_channel();
                let cancel = tokio_util::sync::CancellationToken::new();
                let restored = xai_chat_state::ChatStateActor::spawn(
                    full.chat_history,
                    sampling,
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(session.persistence.tx.clone())),
                    event_tx,
                    cancel.clone(),
                );
                assert_eq!(restored.read_native_history().await.unwrap().checkpoint.unwrap().bytes, checkpoint.bytes);
                cancel.cancel();
                session.actor.chat_state_handle.push_user_message_and_ack(
                    ConversationItem::user("unrelated suffix after pinned response"),
                ).await;
                r14_flush_native_session(&session).await;
                assert_eq!(session.actor.chat_state_handle.read_native_history().await.unwrap().checkpoint.unwrap().bytes, checkpoint.bytes);
                assert_eq!(reopened.read_native_history(&info).await.unwrap().checkpoint.unwrap().bytes, checkpoint.bytes);
                let before = session.actor.chat_state_handle.get_conversation().await;
                let mut expected = before.clone();
                if strip {
                    let position = expected.iter().position(|item| matches!(item, ConversationItem::Reasoning(_))).unwrap();
                    assert!(position >= boundary);
                    expected.remove(position);
                    assert!(matches!(
                        session.actor.chat_state_handle.strip_model_bound_history().await,
                        xai_chat_state::StripOutcome::Applied { stripped: 1 },
                    ));
                } else {
                    let assistant = expected.iter_mut().enumerate().find_map(|(index, item)| match item {
                        ConversationItem::Assistant(assistant) if index >= boundary => Some(assistant),
                        _ => None,
                    }).unwrap();
                    assistant.content = Arc::from("rewritten pinned response");
                    session.actor.chat_state_handle.replace_conversation_for_compaction(expected.clone());
                }
                r14_flush_native_session(&session).await;
                let actual = session.actor.chat_state_handle.get_conversation().await;
                assert_eq!(serde_json::to_value(&actual).unwrap(), serde_json::to_value(&expected).unwrap());
                assert_eq!(serde_json::to_value(&actual[..boundary]).unwrap(), serde_json::to_value(&before[..boundary]).unwrap());
                // formal ruling (lab 677c222) and the strip addendum (lab 76b4b59): strip and rewrite
                // both settle; each is the first compound. Stale is not accepted for either leg.
                let reloaded = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
                {
                    let leg = if strip { "R15 F1 strip" } else { "R15 F1 rewrite" };
                    let live = session.actor.chat_state_handle.read_native_history().await
                        .unwrap_or_else(|error| panic!("{leg}: must land as the first compound; error={error:?}"))
                        .checkpoint.unwrap();
                    kpw_assert_first_compound(leg, &directory, &checkpoint, &before, &actual, &live);
                    assert_eq!(reloaded.read_native_history(&info).await.unwrap().checkpoint.unwrap().bytes, live.bytes,
                        "{leg}: the reopened reader sees the first compound");
                }
                let full = reloaded.load_session(&info).await.unwrap();
                let light = reloaded.load_session_without_updates(&info).await.unwrap();
                assert_eq!(serde_json::to_value(&full.chat_history).unwrap(), serde_json::to_value(&expected).unwrap());
                assert_eq!(serde_json::to_value(&light.chat_history).unwrap(), serde_json::to_value(&expected).unwrap());
                assert_ne!(std::fs::read(directory.join("authority.json")).unwrap(), authority,
                    "R15 F1: the first compound replaced the legacy head");
                let _ = &current;
                for (path, bytes) in blobs {
                    assert_eq!(std::fs::read(path).unwrap(), bytes);
                }
                assert_eq!(server.messages_request_count(), 1);
            }
        })
        .await;
}

async fn r17_unleased_output(frames: Vec<Value>, pin: Option<&str>) -> Value {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(frames));
    let mut config = xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_retries: Some(0),
        max_completion_tokens: Some(4096),
        ..Default::default()
    };
    if let Some(pin) = pin {
        config.extra_headers.insert(
            xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER.into(),
            pin.into(),
        );
    }
    let (events, _received) = tokio::sync::mpsc::unbounded_channel();
    let sampler = xai_grok_sampler::SamplerActor::spawn(
        config.clone(),
        xai_grok_sampler::RetryPolicy {
            max_retries: 0,
            ..Default::default()
        },
        events,
    );
    let result = tokio::time::timeout(
        NATIVE_TIMEOUT,
        sampler.submit_and_collect_with_config(
            xai_grok_sampler::RequestId::random(),
            xai_grok_sampling_types::ConversationRequest {
                items: vec![ConversationItem::user("find the account")],
                ..Default::default()
            },
            config,
        ),
    )
    .await
    .unwrap();
    let (response, _) = result.result.expect("unleased ordinary response completes");
    assert_eq!(server.messages_request_count(), 1);
    native_response_observation(&response)
}

async fn r17_run_primary_turn(session: &NativeHistorySession, request_id: &str) -> TurnOutcome {
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("find the account"))
        .await;
    tokio::time::timeout(
        Duration::from_secs(60),
        session.actor.process_conversation_turn_with_recovery(
            request_id,
            None,
            None,
            None,
            &mut length_salvage::LengthSalvage::new(None),
            &mut Default::default(),
        ),
    )
    .await
    .expect("real primary turn deadline")
    .expect("real primary turn completes")
}

fn r17_length_frames() -> Vec<Value> {
    let mut frames = native_history_frames();
    let terminal = frames.len() - 2;
    frames[terminal]["delta"]["stop_reason"] = json!("max_tokens");
    frames.splice(terminal..terminal, [
        json!({"type":"content_block_start","index":5,"content_block":{
            "type":"tool_use","id":"toolu_r17_length","name":"todo_write","input":{
                "merge":false,"todos":[{"id":"r17-length","content":"record completed item","status":"completed"}]}
        }}),
        json!({"type":"content_block_stop","index":5}),
    ]);
    frames
}

async fn r17_length_salvage_observation() {
    use crate::session::storage::StorageAdapter;
    let ordinary = r17_unleased_output(r17_length_frames(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(r17_length_frames()));
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let session = NativeHistorySession::new(&server).await;
    *session.actor.agent.borrow_mut() = test_grok_build_agent_with_todo().await;
    session
        .actor
        .workspace_ops
        .bind_local_session(
            &session.actor.session_id_string(),
            session.actor.tool_context.cwd.as_path().to_path_buf(),
            session.actor.tool_context.hunk_tracker_handle.clone(),
            session.actor.agent.borrow().tool_bridge().toolset(),
            None,
        )
        .unwrap();
    let outcome = r17_run_primary_turn(&session, "r17-length").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { ref tools_called, .. } if tools_called == &["todo_write"]),
        "R16 Astra-F1: Length salvage still dispatches the complete ordinary tool once"
    );
    r14_flush_native_session(&session).await;
    assert_eq!(server.messages_request_count(), 2);
    let events = session.observed.lock().unwrap();
    let completions: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            xai_grok_sampler::SamplingEvent::Completed { response, .. } => Some(response.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(completions.len(), 2);
    assert_eq!(
        native_response_observation(completions[0]),
        ordinary,
        "R16 Astra-F1: Length response output equals the unleased base"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, xai_grok_sampler::SamplingEvent::Failed { .. }))
    );
    drop(events);
    let live = session.actor.chat_state_handle.read_native_history().await;
    assert!(
        live.is_ok(),
        "R16 Astra-F1: the salvage reminder must not invalidate committed native views; error={:?}",
        live.as_ref().err()
    );
    let checkpoint = live.unwrap().checkpoint.unwrap();
    assert_eq!(
        checkpoint.source.responses.len(),
        2,
        "R16 Astra-F1: the next primary sampling iteration captures another native response"
    );
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let info = session.actor.session_info.clone();
    let disk = adapter
        .read_native_history(&info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert_eq!(disk.bytes, checkpoint.bytes);
    let full = adapter.load_session(&info).await.unwrap();
    let light = adapter.load_session_without_updates(&info).await.unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&light.chat_history).unwrap()
    );
    let reminder = full
        .chat_history
        .iter()
        .position(|item| {
            item.text_content()
                .contains(sampler_turn::OUTPUT_TOKEN_LIMIT_REMINDER)
        })
        .unwrap();
    let tool_call = full.chat_history.iter().position(|item| matches!(item, ConversationItem::Assistant(a) if a.tool_calls.iter().any(|tool| tool.id.as_ref() == "toolu_r17_length"))).unwrap();
    assert!(
        tool_call < reminder,
        "R16 Astra-F1: the existing reminder follows the real response commit"
    );
    assert!(
        server
            .requests()
            .last()
            .unwrap()
            .body
            .as_ref()
            .unwrap()
            .to_string()
            .contains("exceeded the output token limit"),
        "the same reminder reaches the next actual request"
    );
    let current: Value = serde_json::from_slice(
        &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
    )
    .unwrap();
    let active = native_blob(session.directory.path(), &current["active"]);
    for link in active["view_links"].as_array().unwrap() {
        let index = link["view_item"].as_u64().unwrap() as usize;
        assert_ne!(
            index, reminder,
            "no source may link to the salvage reminder"
        );
        assert!(matches!(
            &full.chat_history[index],
            ConversationItem::Reasoning(_)
                | ConversationItem::Discovery { .. }
                | ConversationItem::Assistant(_)
        ));
    }
}

#[test]
fn native_history_length_salvage_preserves_committed_views() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, r17_length_salvage_observation());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[derive(Clone, Copy, Debug)]
enum R18ReasoningShape {
    Redacted,
    Empty,
    Discarded,
    CloseOrder,
}

fn r18_reasoning_frames(shape: R18ReasoningShape) -> Vec<Value> {
    let mut frames = native_history_frames();
    let replacement = match shape {
        R18ReasoningShape::Redacted => vec![
            json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque-data"}}),
            json!({"type":"content_block_stop","index":1}),
        ],
        R18ReasoningShape::Empty => vec![
            json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_stop","index":1}),
        ],
        R18ReasoningShape::Discarded => vec![
            json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"discarded-first","signature":"first-signature"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":8,"content_block":{"type":"thinking","thinking":"retained-last","signature":"last-signature"}}),
            json!({"type":"content_block_stop","index":8}),
            json!({"type":"content_block_start","index":9,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_stop","index":9}),
        ],
        R18ReasoningShape::CloseOrder => vec![
            json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"retained-last","signature":"last-signature"}}),
            json!({"type":"content_block_start","index":8,"content_block":{"type":"thinking","thinking":"discarded-first","signature":"first-signature"}}),
            json!({"type":"content_block_stop","index":8}),
            json!({"type":"content_block_stop","index":1}),
        ],
    };
    frames.splice(4..8, replacement);
    frames
}

async fn r18_reasoning_observation(shape: R18ReasoningShape) {
    use crate::session::storage::StorageAdapter;
    let frames = r18_reasoning_frames(shape);
    let ordinary = r17_unleased_output(frames.clone(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(frames));
    let session = NativeHistorySession::new(&server).await;
    let outcome = r17_run_primary_turn(&session, "r18-reasoning").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { ref tools_called, .. } if tools_called.is_empty())
    );
    r14_flush_native_session(&session).await;
    let events = session.observed.lock().unwrap();
    let completed: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            xai_grok_sampler::SamplingEvent::Completed { response, .. } => Some(response.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 1);
    assert_eq!(
        native_response_observation(completed[0]),
        ordinary,
        "R16 Astra-F2: ordinary reasoning output is unchanged for {shape:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, xai_grok_sampler::SamplingEvent::Failed { .. }))
    );
    drop(events);
    let live = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let info = session.actor.session_info.clone();
    assert_eq!(
        adapter
            .read_native_history(&info)
            .await
            .unwrap()
            .checkpoint
            .unwrap()
            .bytes,
        live.bytes
    );
    let full = adapter.load_session(&info).await.unwrap();
    let light = adapter.load_session_without_updates(&info).await.unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&light.chat_history).unwrap()
    );
    let record: Value = serde_json::from_slice(
        &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
    )
    .unwrap();
    let source = native_blob(session.directory.path(), &record["source"]);
    let active = native_blob(session.directory.path(), &record["active"]);
    let ledger = native_blob(session.directory.path(), &record["ledger"]);
    assert_eq!(source["responses"].as_array().unwrap().len(), 1);
    assert_eq!(source["responses"][0]["status"], "Accepted");
    let mut reasoning_sources = 0;
    let mut linked_reasoning = 0;
    for block in source["ordered_blocks"].as_array().unwrap() {
        let raw = native_blob(session.directory.path(), &block["block"]);
        if !matches!(raw["type"].as_str(), Some("thinking" | "redacted_thinking")) {
            continue;
        }
        reasoning_sources += 1;
        let retained = (raw["type"] == "thinking"
            && ["thinking", "signature"]
                .iter()
                .any(|field| raw[*field].as_str().is_some_and(|value| !value.is_empty())))
            || (raw["type"] == "redacted_thinking"
                && raw["data"].as_str().is_some_and(|value| !value.is_empty()));
        let coordinate = &block["coordinates"];
        let views: Vec<_> = active["view_links"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|link| &link["source"] == coordinate)
            .collect();
        let accounting: Vec<_> = ledger["accounting"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|link| &link["source"] == coordinate)
            .collect();
        assert_eq!(accounting.len(), 1);
        if retained {
            linked_reasoning += 1;
            assert_eq!(
                views.len(),
                1,
                "the actually committed reasoning must retain one view"
            );
            assert_eq!(views[0]["role"], "Reasoning");
            let item = &full.chat_history[views[0]["view_item"].as_u64().unwrap() as usize];
            let ConversationItem::Reasoning(reasoning) = item else {
                panic!("committed thinking source must link to reasoning");
            };
            if raw["type"] == "redacted_thinking" {
                assert!(reasoning.summary.is_empty());
                assert_eq!(reasoning.encrypted_content, None);
                assert_eq!(reasoning.redacted_thinking.as_deref(), raw["data"].as_str());
            } else {
                let expected_summary = if raw["thinking"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                {
                    json!([{"type":"summary_text","text":raw["thinking"]}])
                } else {
                    json!([])
                };
                assert_eq!(
                    serde_json::to_value(&reasoning.summary).unwrap(),
                    expected_summary
                );
                assert_eq!(
                    reasoning.encrypted_content.as_deref(),
                    raw["signature"]
                        .as_str()
                        .filter(|signature| !signature.is_empty())
                );
            }
        } else {
            assert!(
                views.is_empty(),
                "R16 Astra-F2: inert or discarded reasoning must be source-only for {shape:?}; raw={raw}"
            );
            assert!(accounting[0]["view_item"].is_null() && accounting[0]["view_digest"].is_null());
            assert_eq!(accounting[0]["role"], "SourceOnly");
        }
    }
    assert_eq!(
        reasoning_sources,
        match shape {
            R18ReasoningShape::Discarded => 3,
            R18ReasoningShape::CloseOrder => 2,
            _ => 1,
        }
    );
    assert_eq!(
        linked_reasoning,
        match shape {
            R18ReasoningShape::Discarded | R18ReasoningShape::CloseOrder => 2,
            R18ReasoningShape::Redacted => 1,
            R18ReasoningShape::Empty => 0,
        }
    );
    assert_eq!(server.messages_request_count(), 1);
}

#[test]
fn native_history_inert_reasoning_is_source_only() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async {
                for shape in [R18ReasoningShape::Redacted, R18ReasoningShape::Empty] {
                    r18_reasoning_observation(shape).await;
                }
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn native_history_redacted_replayed_next_request() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async {
                let first_frames = vec![
                    json!({"type":"message_start","message":{
                        "id":"msg_redacted_turn1","type":"message","role":"assistant","model":"test",
                        "content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0,
                            "cache_read_input_tokens":4,"cache_creation_input_tokens":0,
                            "cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0}}
                    }}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"step one","signature":"sig-one"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque-native-replay"}}),
                    json!({"type":"content_block_stop","index":1}),
                    json!({"type":"content_block_start","index":2,"content_block":{
                        "type":"tool_use","id":"toolu_redacted_native","name":"todo_write","input":{
                            "merge":false,"todos":[{"id":"redacted-1","content":"check replay","status":"completed"}]}
                    }}),
                    json!({"type":"content_block_stop","index":2}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{
                        "input_tokens":11,"output_tokens":7,"thinking_tokens":2,"cache_read_input_tokens":4}}
                    ),
                    json!({"type":"message_stop"}),
                ];
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response("/v1/messages", native_history_script(first_frames));
                server.enqueue_response(
                    "/v1/messages",
                    native_history_script(native_history_frames()),
                );
                let session = NativeHistorySession::new(&server).await;
                *session.actor.agent.borrow_mut() = test_grok_build_agent_with_todo().await;
                session
                    .actor
                    .workspace_ops
                    .bind_local_session(
                        &session.actor.session_id_string(),
                        session.actor.tool_context.cwd.as_path().to_path_buf(),
                        session.actor.tool_context.hunk_tracker_handle.clone(),
                        session.actor.agent.borrow().tool_bridge().toolset(),
                        None,
                    )
                    .unwrap();
                let outcome = r17_run_primary_turn(&session, "redacted-native-replay").await;
                assert!(
                    matches!(outcome, TurnOutcome::Completed { ref tools_called, .. } if tools_called == &["todo_write"]),
                    "expected completed tool turn"
                );
                r14_flush_native_session(&session).await;
                assert_eq!(server.messages_request_count(), 2);
                let second_body = server.requests().last().unwrap().body.clone().unwrap();
                let messages = second_body["messages"].as_array().unwrap();
                let assistant = messages
                    .iter()
                    .find(|m| m["role"] == "assistant")
                    .expect("second request must replay the assistant turn");
                let blocks: Vec<Value> = assistant["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|b| {
                        let mut b = b.clone();
                        if let Some(obj) = b.as_object_mut() {
                            obj.remove("cache_control");
                        }
                        b
                    })
                    .collect();
                let thinking_pos = blocks
                    .iter()
                    .position(|b| b["type"] == "thinking" && b["signature"] == "sig-one")
                    .expect("thinking block must be present");
                let redacted_pos = blocks
                    .iter()
                    .position(|b| b["type"] == "redacted_thinking" && b["data"] == "opaque-native-replay")
                    .expect("redacted_thinking block must be replayed in next request body");
                let tool_use_pos = blocks
                    .iter()
                    .position(|b| b["type"] == "tool_use" && b["id"] == "toolu_redacted_native")
                    .expect("tool_use block must be present");
                assert!(
                    thinking_pos < redacted_pos && redacted_pos < tool_use_pos,
                    "redacted_thinking must remain in place between thinking and tool_use: {blocks:?}"
                );
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn native_history_discarded_reasoning_is_source_only() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async {
                for shape in [R18ReasoningShape::Discarded, R18ReasoningShape::CloseOrder] {
                    r18_reasoning_observation(shape).await;
                }
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

fn r18_terminal_observation(events: &[xai_grok_sampler::SamplingEvent]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match event {
            xai_grok_sampler::SamplingEvent::Completed { response, .. } => {
                Some(json!({"completed":native_response_observation(response)}))
            }
            xai_grok_sampler::SamplingEvent::Failed { error, .. } => Some(json!({"failed":error})),
            xai_grok_sampler::SamplingEvent::Retrying { .. } => {
                panic!("ordinary matrix must not retry")
            }
            _ => None,
        })
        .collect()
}

async fn r18_primary_outcome(session: &NativeHistorySession, request_id: &str) -> Value {
    session.actor.attach_non_interactive.set(true);
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("find the account"))
        .await;
    match tokio::time::timeout(
        Duration::from_secs(60),
        session.actor.process_conversation_turn_with_recovery(
            request_id,
            None,
            None,
            None,
            &mut length_salvage::LengthSalvage::new(None),
            &mut Default::default(),
        ),
    )
    .await
    .expect("matrix primary deadline")
    {
        Ok(TurnOutcome::Completed {
            tools_called,
            structured_output,
            stop,
        }) => {
            let stop = match stop {
                CompletedStop::EndTurn => json!("EndTurn"),
                CompletedStop::MaxTokens => json!("MaxTokens"),
                CompletedStop::Refusal(reason) => json!({"Refusal":reason}),
                CompletedStop::ContextWindowExceeded => json!("ContextWindowExceeded"),
            };
            json!({"completed":{"tools":tools_called,"structured_output":structured_output,"stop":stop}})
        }
        Ok(_) => panic!("matrix expected ordinary completion or the base terminal failure"),
        Err(error) => json!({"failed":error}),
    }
}

async fn r18_unleased_terminal(frames: Vec<Value>, pin: Option<&str>) -> Vec<Value> {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(frames));
    let mut config = xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_retries: Some(0),
        max_completion_tokens: Some(4096),
        ..Default::default()
    };
    if let Some(pin) = pin {
        config.extra_headers.insert(
            xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER.into(),
            pin.into(),
        );
    }
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let sampler = xai_grok_sampler::SamplerActor::spawn(
        config.clone(),
        xai_grok_sampler::RetryPolicy {
            max_retries: 0,
            ..Default::default()
        },
        events,
    );
    let result = tokio::time::timeout(
        NATIVE_TIMEOUT,
        sampler.submit_and_collect_with_config(
            xai_grok_sampler::RequestId::random(),
            xai_grok_sampling_types::ConversationRequest {
                items: vec![ConversationItem::user("find the account")],
                ..Default::default()
            },
            config,
        ),
    )
    .await
    .unwrap();
    let mut observed = Vec::new();
    loop {
        let event = tokio::time::timeout(NATIVE_TIMEOUT, received.recv())
            .await
            .unwrap()
            .unwrap();
        let terminal = matches!(
            event,
            xai_grok_sampler::SamplingEvent::Completed { .. }
                | xai_grok_sampler::SamplingEvent::Failed { .. }
        );
        observed.push(event);
        if terminal {
            break;
        }
    }
    assert_eq!(server.messages_request_count(), 1);
    let terminals = r18_terminal_observation(&observed);
    assert_eq!(terminals.len(), 1);
    assert_eq!(
        result.result.is_ok(),
        terminals[0].get("completed").is_some()
    );
    terminals
}

fn r18_assert_native_links(directory: &std::path::Path, history: &[ConversationItem]) {
    let record: Value = serde_json::from_slice(
        &std::fs::read(directory.join("native_history/current.json")).unwrap(),
    )
    .unwrap();
    let source = native_blob(directory, &record["source"]);
    let active = native_blob(directory, &record["active"]);
    for link in active["view_links"].as_array().unwrap() {
        let block = source["ordered_blocks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|block| block["coordinates"] == link["source"])
            .unwrap();
        let raw = native_blob(directory, &block["block"]);
        let item = &history[link["view_item"].as_u64().unwrap() as usize];
        match raw["type"].as_str().unwrap() {
            "thinking" => {
                assert!(matches!(item, ConversationItem::Reasoning(_)));
                assert_eq!(link["role"], "Reasoning");
            }
            "server_tool_use" | "tool_search_tool_result" => {
                assert!(matches!(item, ConversationItem::Discovery { .. }));
                assert_eq!(link["role"], "Discovery");
            }
            "text" | "tool_use" => assert!(matches!(item, ConversationItem::Assistant(_))),
            kind => panic!("matrix found a false active link for {kind}"),
        }
    }
}

async fn r18_unknown_primary_cell(
    case: &str,
    frames: Vec<Value>,
    expected_error: Option<&str>,
) -> (Value, Vec<Value>, Vec<Value>) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut expected_usage = serde_json::Map::new();
    let strict = matches!(
        case,
        "unknown-delta" | "unknown-block-prefix" | "unknown-block-native" | "unknown-event"
    );
    let admitted = !matches!(
        case,
        "unknown-delta" | "unknown-block-prefix" | "unknown-event"
    );
    let consumed = match case {
        "unknown-delta" => 3,
        "unknown-block-prefix" | "unknown-event" => 1,
        "unknown-block-native" => 15,
        _ => frames.len(),
    };
    let partial_reason = if strict {
        NativeUnavailable::Failed
    } else {
        NativeUnavailable::Fidelity
    };
    for frame in frames.iter().take(consumed) {
        let usage = match frame["type"].as_str() {
            Some("message_start") => &frame["message"]["usage"],
            Some("message_delta") => &frame["usage"],
            _ => continue,
        };
        expected_usage.extend(usage.as_object().unwrap().clone());
    }
    let ordinary = r18_unleased_terminal(frames.clone(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(frames));
    let session = NativeHistorySession::new(&server).await;
    let outcome = r18_primary_outcome(&session, case).await;
    assert_eq!(
        outcome.get("failed").is_some(),
        expected_error.is_some(),
        "R19 matrix: primary outcome for {case}"
    );
    loop {
        let notified = session.native_end_processed.notified();
        if session
            .native_ended
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            break;
        }
        tokio::time::timeout(NATIVE_TIMEOUT, notified)
            .await
            .unwrap();
    }
    r14_flush_native_session(&session).await;
    {
        let events = session.observed.lock().unwrap();
        assert_eq!(
            r18_terminal_observation(&events),
            ordinary,
            "R19 matrix: ordinary terminal equality for {case}"
        );
    }
    if let Some(error_type) = expected_error {
        let failed = ordinary[0]["failed"]["message"].as_str().unwrap();
        assert!(
            failed.contains(error_type),
            "unchanged ordinary {error_type}: {failed}"
        );
        assert!(!failed.contains("unfaithful_messages_capture"));
        if error_type == "stop_reason_unknown" {
            assert!(failed.contains("future_stop"));
        }
    }
    if strict {
        assert_eq!(ordinary.len(), 1);
        assert_eq!(ordinary[0]["failed"]["kind"], json!("Serialization"));
        assert_eq!(ordinary[0]["failed"]["is_retryable"], false);
        {
            let events = session.observed.lock().unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Failed { .. }))
                    .count(),
                1
            );
            assert!(!events.iter().any(|event| matches!(
                event,
                xai_grok_sampler::SamplingEvent::Completed { .. }
                    | xai_grok_sampler::SamplingEvent::Retrying { .. }
            )));
            let attempts: Vec<_> = events
                .iter()
                .enumerate()
                .filter_map(|(position, event)| match event {
                    xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                        evidence: NativeEvidenceEvent::Attempt(evidence),
                        ..
                    } => Some((position, evidence)),
                    _ => None,
                })
                .collect();
            assert_eq!(attempts.len(), 1);
            let (position, attempt) = attempts[0];
            assert_eq!(
                attempt.admitted, admitted,
                "AM14 admission follows the consumed prefix"
            );
            assert!(!attempt.stream_complete);
            assert_eq!(
                attempt.status,
                NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed)
            );
            assert!(attempt.view_roles.is_empty() && attempt.view_digests.is_empty());
            if !admitted {
                assert!(
                    attempt.blocks.is_empty(),
                    "AM14 unseen native frames cannot force admission"
                );
            }
            assert_eq!(attempt.usage["output_tokens"], 0);
            assert_eq!(
                attempt.usage,
                expected_usage
                    .clone()
                    .into_iter()
                    .collect::<std::collections::BTreeMap<_, _>>()
            );
            assert_eq!(attempt.http_dispatches, 1);
            let terminal = events
                .iter()
                .position(|event| matches!(event, xai_grok_sampler::SamplingEvent::Failed { .. }))
                .unwrap();
            let end = events
                .iter()
                .position(|event| {
                    matches!(
                        event,
                        xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                            evidence: NativeEvidenceEvent::End,
                            ..
                        }
                    )
                })
                .unwrap();
            assert!(position < terminal && terminal < end);
        }
        if !admitted {
            let live = session
                .actor
                .chat_state_handle
                .read_native_history()
                .await
                .unwrap();
            assert!(
                live.checkpoint.is_none(),
                "AM14 before-admission failure publishes no checkpoint"
            );
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                session.directory.path().to_path_buf(),
            );
            let info = session.actor.session_info.clone();
            assert!(
                adapter
                    .read_native_history(&info)
                    .await
                    .unwrap()
                    .checkpoint
                    .is_none()
            );
            let full = adapter.load_session(&info).await.unwrap();
            let light = adapter.load_session_without_updates(&info).await.unwrap();
            assert_eq!(
                serde_json::to_value(&full.chat_history).unwrap(),
                serde_json::to_value(&light.chat_history).unwrap()
            );
            assert_eq!(server.messages_request_count(), 1);
            return (Value::Null, Vec::new(), Vec::new());
        }
    }
    let directory = session.directory.path();
    let bytes = std::fs::read(directory.join("native_history/current.json")).unwrap_or_default();
    let record: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(
        record["schema_version"], 3,
        "R19: admitted capture error must retain a sealed partial envelope on disk for {case}"
    );
    let source = native_blob(directory, &record["source"]);
    let active = native_blob(directory, &record["active"]);
    let ledger = native_blob(directory, &record["ledger"]);
    let responses = source["responses"].as_array().unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["status"],
        serde_json::to_value(NativeResponseStatus::PartialTerminal(partial_reason)).unwrap()
    );
    assert_eq!(responses[0]["stream_complete"], false);
    assert_eq!(responses[0]["provider_response_id"], "msg_native_history");
    assert!(active["view_links"].as_array().unwrap().is_empty());
    assert_eq!(ledger["usage"].as_array().unwrap().len(), 1);
    assert_eq!(
        ledger["usage"][0]["observed"],
        Value::Object(expected_usage)
    );
    assert_eq!(ledger["usage"][0]["http_dispatches"], 1);
    let mut raw_blocks = Vec::new();
    let mut partials = Vec::new();
    for (ordinal, block) in source["ordered_blocks"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        assert_eq!(block["arrival_ordinal"], ordinal);
        raw_blocks.push(native_blob(directory, &block["block"]));
        partials.push(if block["partial"].is_object() {
            native_blob(directory, &block["partial"])
        } else {
            Value::Null
        });
    }
    if case == "unknown-block-native" {
        assert!(
            raw_blocks
                == vec![
                    json!({"type":"text","text":"before"}),
                    json!({"type":"thinking","thinking":"step by step","signature":"signed"}),
                    json!({"type":"server_tool_use","id":"srvtoolu_native_history","name":"tool_search_tool_regex","input":{"query":"account"}}),
                    json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_native_history",
                "content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"read_file"}]}}),
                    json!({"type":"text","text":"after"})
                ],
            "AM14 exact post-native safe prefix"
        );
        assert!(partials.iter().all(Value::is_null));
    }
    {
        let events = session.observed.lock().unwrap();
        let attempts: Vec<_> = events
            .iter()
            .enumerate()
            .filter_map(|(position, event)| match event {
                xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                    evidence: NativeEvidenceEvent::Attempt(evidence),
                    ..
                } => Some((position, evidence)),
                _ => None,
            })
            .collect();
        assert_eq!(
            attempts.len(),
            1,
            "R19: one sealed attempt, never discarded for {case}"
        );
        let (position, evidence) = attempts[0];
        assert!(evidence.admitted);
        assert_eq!(
            evidence.status,
            NativeResponseStatus::PartialTerminal(partial_reason)
        );
        assert!(!evidence.stream_complete);
        assert!(evidence.view_roles.is_empty() && evidence.view_digests.is_empty());
        let terminal = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    xai_grok_sampler::SamplingEvent::Failed { .. }
                        | xai_grok_sampler::SamplingEvent::Completed { .. }
                )
            })
            .unwrap();
        assert!(
            position < terminal,
            "R19: partial evidence precedes the unchanged terminal"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, xai_grok_sampler::SamplingEvent::Retrying { .. }))
        );
    }
    let live = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .expect("actor acknowledged the source-only generation");
    assert_eq!(live.bytes.as_ref(), bytes.as_slice());
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        directory.to_path_buf(),
    );
    let info = session.actor.session_info.clone();
    let loaded = adapter
        .read_native_history(&info)
        .await
        .unwrap()
        .checkpoint
        .expect("real adapter reload retains the source-only generation");
    assert_eq!(loaded.bytes, live.bytes);
    let full = adapter.load_session(&info).await.unwrap();
    let light = adapter.load_session_without_updates(&info).await.unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&light.chat_history).unwrap()
    );
    loaded.matches_history(&full.chat_history).unwrap();
    assert_eq!(server.messages_request_count(), 1);
    (source, raw_blocks, partials)
}

async fn r18_pin_primary_cell() {
    use crate::session::storage::StorageAdapter;
    const PIN: &str = "r18-primary-matrix-pin";
    let ordinary = r18_unleased_terminal(native_history_frames(), Some(PIN)).await;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let session = NativeHistorySession::new(&server).await;
    let mut config = session
        .actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .unwrap();
    config.extra_headers.insert(
        xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER.into(),
        PIN.into(),
    );
    session
        .actor
        .chat_state_handle
        .update_sampling_config(config);
    assert!(
        r18_primary_outcome(&session, "r18-pin")
            .await
            .get("completed")
            .is_some()
    );
    r14_flush_native_session(&session).await;
    assert_eq!(
        r18_terminal_observation(&session.observed.lock().unwrap()),
        ordinary
    );
    assert_eq!(
        server.requests()[0].header(xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER),
        Some(PIN)
    );
    let live = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let info = session.actor.session_info.clone();
    assert_eq!(
        adapter
            .read_native_history(&info)
            .await
            .unwrap()
            .checkpoint
            .unwrap()
            .bytes,
        live.bytes
    );
    let full = adapter.load_session(&info).await.unwrap();
    let reasoning = full
        .chat_history
        .iter()
        .find_map(|item| match item {
            ConversationItem::Reasoning(reasoning) => Some(reasoning),
            _ => None,
        })
        .unwrap();
    assert_eq!(reasoning.mint_tag.as_deref(), Some(PIN));
    r18_assert_native_links(session.directory.path(), &full.chat_history);
}

async fn r18_first_write_primary_cell() {
    use crate::session::storage::StorageAdapter;
    let ordinary = r18_unleased_terminal(native_history_frames(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let session = NativeHistorySession::new(&server).await;
    let native = session.directory.path().join("native_history");
    std::fs::create_dir(&native).unwrap();
    std::fs::write(
        native.join("blobs"),
        b"r18 first blob directory obstruction",
    )
    .unwrap();
    assert!(
        r18_primary_outcome(&session, "r18-first-write")
            .await
            .get("completed")
            .is_some()
    );
    r14_flush_native_session(&session).await;
    assert_eq!(
        r18_terminal_observation(&session.observed.lock().unwrap()),
        ordinary
    );
    assert!(
        session
            .actor
            .chat_state_handle
            .read_native_history()
            .await
            .is_err()
    );
    assert!(native.join("transaction.lock").exists());
    assert!(!native.join("authority.json").exists() && !native.join("current.json").exists());
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let info = session.actor.session_info.clone();
    assert!(
        adapter
            .read_native_history(&info)
            .await
            .unwrap()
            .checkpoint
            .is_none()
    );
    let full = adapter.load_session(&info).await.unwrap();
    let light = adapter.load_session_without_updates(&info).await.unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&light.chat_history).unwrap()
    );
    assert!(
        full.chat_history
            .iter()
            .any(|item| matches!(item, ConversationItem::Discovery { .. }))
    );
    assert_eq!(server.messages_request_count(), 1);
}

async fn r18_rewrite_primary_cell(rewrite: NativeHistoryRewrite) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let ordinary = r18_unleased_terminal(native_history_frames(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    for _ in 0..2 {
        server.enqueue_response(
            "/v1/messages",
            native_history_script(native_history_frames()),
        );
    }
    let session = NativeHistorySession::new(&server).await;
    session.actor.chat_state_handle.replace_conversation(vec![
        ConversationItem::system("native-history matrix rewrite"),
        ConversationItem::user("<user_info>matrix fixture</user_info>"),
    ]);
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("earlier prompt retained by rewind"))
        .await;
    session.actor.chat_state_handle.increment_prompt_index();
    assert!(
        r18_primary_outcome(&session, "r18-before-rewrite")
            .await
            .get("completed")
            .is_some()
    );
    session.actor.chat_state_handle.increment_prompt_index();
    assert_eq!(session.actor.chat_state_handle.get_prompt_index().await, 2);
    r14_flush_native_session(&session).await;
    assert_eq!(
        r18_terminal_observation(&session.observed.lock().unwrap()),
        ordinary
    );
    let info = session.actor.session_info.clone();
    let native = session.directory.path().join("native_history");
    let authority = std::fs::read(native.join("authority.json")).unwrap();
    let current = std::fs::read(native.join("current.json")).unwrap();
    let before = session.actor.chat_state_handle.get_conversation().await;
    let checkpoint = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    r18_assert_native_links(session.directory.path(), &before);
    let expected = match rewrite {
        NativeHistoryRewrite::Compaction => {
            let items = vec![ConversationItem::user("matrix compacted ordinary summary")];
            session
                .actor
                .chat_state_handle
                .replace_conversation_for_compaction(items.clone());
            items
        }
        NativeHistoryRewrite::Rewind => {
            let sampled_user = before
                .iter()
                .enumerate()
                .filter(|(_, item)| matches!(item, ConversationItem::User(_)))
                .nth(2)
                .unwrap()
                .0;
            let result = session
                .actor
                .handle_rewind(crate::session::RewindRequest {
                    target_prompt_index: 1,
                    force: true,
                    mode: crate::session::RewindMode::ConversationOnly,
                })
                .await
                .unwrap();
            assert!(result.success);
            before[..sampled_user].to_vec()
        }
    };
    r14_flush_native_session(&session).await;
    assert_eq!(
        serde_json::to_value(session.actor.chat_state_handle.get_conversation().await).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(
        checkpoint.matches_history(&expected),
        Err(NativeUnavailable::StaleHistory)
    );
    // formal ruling (lab 677c222): the rewrite over a fresh anchored checkpoint is the first compound.
    let live = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap_or_else(|error| panic!("R18 matrix: the {rewrite:?} must land as the first compound; error={error:?}"))
        .checkpoint
        .unwrap();
    kpw_assert_first_compound(&format!("R18 matrix {rewrite:?}"), &native, &checkpoint, &before, &expected, &live);
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    assert_eq!(
        serde_json::to_value(adapter.load_session(&info).await.unwrap().chat_history).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(
        serde_json::to_value(
            adapter
                .load_session_without_updates(&info)
                .await
                .unwrap()
                .chat_history
        )
        .unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(
        adapter.read_native_history(&info).await.unwrap().checkpoint.unwrap().bytes,
        live.bytes
    );
    assert_ne!(
        std::fs::read(native.join("authority.json")).unwrap(),
        authority,
        "R18 matrix: the first compound replaced the legacy head"
    );
    let (authority, current) = (
        std::fs::read(native.join("authority.json")).unwrap(),
        std::fs::read(native.join("current.json")).unwrap(),
    );
    session.observed.lock().unwrap().clear();
    assert!(
        r18_primary_outcome(&session, "r18-after-rewrite")
            .await
            .get("completed")
            .is_some()
    );
    r14_flush_native_session(&session).await;
    assert_eq!(
        r18_terminal_observation(&session.observed.lock().unwrap()),
        ordinary,
        "R18 matrix: a real rewrite must not alter the next ordinary outcome"
    );
    // After the first compound the session is a compound lineage: the next turn's native
    // checkpoint commits on top of it (higher generation, still a compound record, memory ==
    // the live checkpoint).
    let head: Value = serde_json::from_slice(&std::fs::read(native.join("authority.json")).unwrap()).unwrap();
    let rewrite_head: Value = serde_json::from_slice(&authority).unwrap();
    assert_eq!(head["record_kind"], "native_compound_commit");
    assert!(
        head["high_water"].as_u64() > rewrite_head["high_water"].as_u64(),
        "R18 matrix: the next turn did not commit on top of the first compound"
    );
    let next = session.actor.chat_state_handle.read_native_history().await.unwrap().checkpoint.unwrap();
    assert!(next.matches_history(&session.actor.chat_state_handle.get_conversation().await).is_ok());
    let _ = current;
    assert_eq!(server.messages_request_count(), 2);
}

async fn r18_ordinary_turn_matrix() {
    for (case, position, kind) in [
        ("unknown-block-prefix", 1, "future_block"),
        ("unknown-block-native", 15, "web_search_tool_result"),
    ] {
        let mut frames = native_history_frames();
        frames.splice(position..position, [
            json!({"type":"content_block_start","index":9,"content_block":{"type":kind,"content":[]}}),
            json!({"type":"content_block_stop","index":9}),
        ]);
        r18_unknown_primary_cell(case, frames, Some("serialization error: ")).await;
    }
    let mut frames = native_history_frames();
    frames.insert(1, json!({"type":"future_event","value":"liveness"}));
    r18_unknown_primary_cell("unknown-event", frames, Some("serialization error: ")).await;
    let mut frames = native_history_frames();
    frames.insert(3, json!({"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{"type":"web_search_result_location","url":"https://example.invalid/evidence"}}}));
    r18_unknown_primary_cell("unknown-delta", frames, Some("serialization error: ")).await;
    let mut frames = native_history_frames();
    let terminal = frames.len() - 2;
    frames[terminal]["delta"]["stop_reason"] = json!("future_stop");
    r18_unknown_primary_cell("unknown-stop", frames, Some("stop_reason_unknown")).await;
    r19_malformed_client_input_observation().await;
    r17_length_salvage_observation().await;
    for shape in [
        R18ReasoningShape::Redacted,
        R18ReasoningShape::Empty,
        R18ReasoningShape::Discarded,
        R18ReasoningShape::CloseOrder,
    ] {
        r18_reasoning_observation(shape).await;
    }
    r18_pin_primary_cell().await;
    for rewrite in [
        NativeHistoryRewrite::Compaction,
        NativeHistoryRewrite::Rewind,
    ] {
        r18_rewrite_primary_cell(rewrite).await;
    }
    r18_first_write_primary_cell().await;
}

#[test]
fn native_history_ordinary_turn_matrix() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, r18_ordinary_turn_matrix());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn r19_malformed_client_input_observation() {
    let mut frames = native_history_frames()[..15].to_vec();
    frames.extend([
        json!({"type":"content_block_start","index":5,"content_block":{
            "type":"tool_use","id":"toolu_truncated","name":"read_file","input":{}}}),
        json!({"type":"content_block_delta","index":5,"delta":{
            "type":"input_json_delta","partial_json":"{\"path\":\"broken\""}}),
        json!({"type":"content_block_stop","index":5}),
    ]);
    frames.extend(native_history_frames()[15..].iter().cloned());
    let (source, raw, partials) =
        r18_unknown_primary_cell("malformed-client-json", frames, Some("invalid_tool_args")).await;
    let blocks = source["ordered_blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 6);
    assert!(
        blocks[..5]
            .iter()
            .all(|block| block["state"] == "ClosedFaithful")
    );
    assert!(blocks[5]["state"].get("Unavailable").is_some());
    assert_eq!(
        raw[..5],
        [
            json!({"type":"text","text":"before"}),
            json!({"type":"thinking","thinking":"step by step","signature":"signed"}),
            json!({"type":"server_tool_use","id":"srvtoolu_native_history",
            "name":"tool_search_tool_regex","input":{"query":"account"}}),
            native_history_frames()[11]["content_block"].clone(),
            json!({"type":"text","text":"after"}),
        ]
    );
    assert_eq!(
        raw[5],
        json!({"type":"tool_use","id":"toolu_truncated","name":"read_file","input":{}})
    );
    assert!(partials[..5].iter().all(Value::is_null));
    assert_eq!(partials[5], "{\"path\":\"broken\"");
}

#[test]
fn native_history_malformed_tool_input_retains_partial_after_reload() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new()
                .block_on(&runtime, r19_malformed_client_input_observation());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[derive(Clone, Copy)]
enum R20CapacityPayload {
    Text,
    ToolInput,
}

fn r20_capacity_value(kind: R20CapacityPayload, index: u32, text: Option<&str>) -> Value {
    match kind {
        R20CapacityPayload::Text => json!({"type":"text","text":text.unwrap_or("")}),
        R20CapacityPayload::ToolInput => json!({"type":"server_tool_use",
            "id":format!("srvtoolu_r20_{index}"),"name":"tool_search_tool_regex",
            "input":text.map_or_else(|| json!({}), |text| json!({"query":text}))}),
    }
}

fn r20_capacity_frames(blocks: u32, kind: R20CapacityPayload) -> Vec<Value> {
    let mut frames = native_history_frames();
    let terminal = frames.split_off(frames.len() - 2);
    for index in 5..5 + blocks {
        let text = "\\".repeat(100_000);
        let delta = match kind {
            R20CapacityPayload::Text => json!({"type":"text_delta","text":text}),
            R20CapacityPayload::ToolInput => json!({"type":"input_json_delta",
                "partial_json":json!({"query":text}).to_string()}),
        };
        frames.extend([
            json!({"type":"content_block_start","index":index,
                "content_block":r20_capacity_value(kind, index, None)}),
            json!({"type":"content_block_delta","index":index,"delta":delta}),
            json!({"type":"content_block_stop","index":index}),
        ]);
    }
    frames.extend(terminal);
    frames
}

async fn r20_capacity_observation() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for (kind, count, fits) in [
        (R20CapacityPayload::Text, 2, true),
        (R20CapacityPayload::Text, 3, false),
        (R20CapacityPayload::ToolInput, 2, true),
        (R20CapacityPayload::ToolInput, 3, false),
    ] {
        let frames = r20_capacity_frames(count, kind);
        let ordinary = r17_unleased_output(frames.clone(), None).await;
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(frames));
        let session = NativeHistorySession::new(&server).await;
        let outcome = r17_run_primary_turn(&session, "r20-capacity").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { ref tools_called, .. } if tools_called.is_empty())
        );
        r14_flush_native_session(&session).await;
        assert_eq!(server.messages_request_count(), 1);
        let events = session.observed.lock().unwrap();
        let completed: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                xai_grok_sampler::SamplingEvent::Completed { response, .. } => Some(response),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 1);
        assert_eq!(native_response_observation(completed[0]), ordinary);
        assert!(!events.iter().any(|event| matches!(
            event,
            xai_grok_sampler::SamplingEvent::Failed { .. }
                | xai_grok_sampler::SamplingEvent::Retrying { .. }
        )));
        let attempts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                    evidence: NativeEvidenceEvent::Attempt(attempt),
                    ..
                } => Some(attempt.clone()),
                _ => None,
            })
            .collect();
        drop(events);
        assert_eq!(attempts.len(), 1);
        let attempt = &attempts[0];
        assert!(
            serde_json::to_vec(attempt.as_ref()).unwrap().len() as u64 <= NATIVE_RESPONSE_BYTES,
            "R20 capacity: sealed envelope must fit the actor response ceiling before handoff"
        );
        let live = session.actor.chat_state_handle.read_native_history().await;
        assert!(
            live.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
            "R20 capacity: admitted fitting or partial evidence must reach the acknowledged checkpoint; error={:?}",
            live.as_ref().err()
        );
        let checkpoint = live.unwrap().checkpoint.unwrap();
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        );
        let info = session.actor.session_info.clone();
        let disk = adapter
            .read_native_history(&info)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(disk.bytes, checkpoint.bytes);
        let full = adapter.load_session(&info).await.unwrap();
        let light = adapter.load_session_without_updates(&info).await.unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        let record: Value = serde_json::from_slice(
            &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
        )
        .unwrap();
        let source = native_blob(session.directory.path(), &record["source"]);
        let active = native_blob(session.directory.path(), &record["active"]);
        let ledger = native_blob(session.directory.path(), &record["ledger"]);
        assert_eq!(source["responses"].as_array().unwrap().len(), 1);
        assert_eq!(ledger["usage"].as_array().unwrap().len(), 1);
        assert_eq!(ledger["usage"][0]["http_dispatches"], 1);
        assert_eq!(ledger["usage"][0]["observed"]["input_tokens"], 11);
        assert_eq!(ledger["usage"][0]["observed"]["output_tokens"], 7);
        assert_eq!(ledger["usage"][0]["observed"]["cache_read_input_tokens"], 4);
        let retained = source["ordered_blocks"].as_array().unwrap();
        assert_eq!(retained.len(), 5 + count as usize);
        let mut stored_bytes = serde_json::to_vec(&source["responses"][0]).unwrap().len();
        for (index, block) in retained.iter().enumerate() {
            let raw = native_blob(session.directory.path(), &block["block"]);
            let bytes = block["block"]["byte_len"].as_u64().unwrap()
                + serde_json::to_vec(block).unwrap().len() as u64;
            assert!(bytes <= NATIVE_BLOCK_BYTES);
            stored_bytes += bytes as usize;
            if index < 7 || fits {
                assert_eq!(block["state"], "ClosedFaithful");
                if index >= 5 {
                    assert_eq!(
                        raw,
                        r20_capacity_value(kind, index as u32, Some(&"\\".repeat(100_000)))
                    );
                }
            } else {
                assert_eq!(block["state"], json!({"Unavailable":"Capacity"}));
                assert_eq!(raw, r20_capacity_value(kind, index as u32, None));
            }
        }
        assert!(stored_bytes as u64 <= NATIVE_RESPONSE_BYTES);
        if fits {
            assert_eq!(source["responses"][0]["status"], "Accepted");
            assert_eq!(source["responses"][0]["stream_complete"], true);
        } else {
            assert_eq!(
                source["responses"][0]["status"],
                json!({"PartialTerminal":"Capacity"})
            );
            assert_eq!(source["responses"][0]["stream_complete"], false);
            assert!(active["view_links"].as_array().unwrap().is_empty());
            let terminal = ledger["lifecycle"]["terminal"].as_object().unwrap();
            assert_eq!(terminal.len(), 1);
            let marker = terminal.values().next().unwrap();
            assert_eq!(marker["outcome"], "Capacity");
            assert_eq!(marker["failed_block"], 7);
            assert!(marker["observed_bytes"].as_u64().unwrap() > 600_000);
        }
    }
}

#[test]
fn native_history_capacity_retains_bounded_partial_after_reload() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, r20_capacity_observation());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn r20a_unleased_messages_reminder() {
    use crate::session::storage::StorageAdapter;
    let ordinary = r17_unleased_output(r17_length_frames(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(r17_length_frames()));
    server.enqueue_response(
        "/v1/messages",
        native_history_script(native_history_frames()),
    );
    let session = NativeHistorySession::new(&server).await;
    *session.actor.agent.borrow_mut() = test_grok_build_agent_with_todo().await;
    session
        .actor
        .workspace_ops
        .bind_local_session(
            &session.actor.session_id_string(),
            session.actor.tool_context.cwd.as_path().to_path_buf(),
            session.actor.tool_context.hunk_tracker_handle.clone(),
            session.actor.agent.borrow().tool_bridge().toolset(),
            None,
        )
        .unwrap();
    let held = session
        .actor
        .chat_state_handle
        .begin_native_capture(
            session.actor.session_id_string(),
            "r20a-reserved-capacity".into(),
            0,
        )
        .await
        .unwrap();
    let outcome = r17_run_primary_turn(&session, "r20a-unleased-length").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { ref tools_called, .. } if tools_called == &["todo_write"])
    );
    r14_flush_native_session(&session).await;
    assert_eq!(server.messages_request_count(), 2);
    let events = session.observed.lock().unwrap();
    assert!(
        !events.iter().any(|event| matches!(
            event,
            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence { .. }
        )),
        "R20a preservation: both ordinary Messages samples are unleased"
    );
    let responses: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            xai_grok_sampler::SamplingEvent::Completed { response, .. } => Some(response.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(responses.len(), 2);
    assert_eq!(native_response_observation(&responses[0]), ordinary);
    drop(events);
    assert!(
        session
            .actor
            .chat_state_handle
            .read_native_history()
            .await
            .unwrap()
            .checkpoint
            .is_none()
    );
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let full = adapter
        .load_session(&session.actor.session_info)
        .await
        .unwrap();
    let light = adapter
        .load_session_without_updates(&session.actor.session_info)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&light.chat_history).unwrap()
    );
    let history = &full.chat_history;
    let call = history
        .iter()
        .position(|item| {
            matches!(item, ConversationItem::Assistant(a)
        if a.tool_calls.iter().any(|tool| tool.id.as_ref() == "toolu_r17_length"))
        })
        .unwrap();
    let result = history
        .iter()
        .position(|item| {
            matches!(item, ConversationItem::ToolResult(tool)
        if tool.tool_call_id == "toolu_r17_length")
        })
        .unwrap();
    let reminders: Vec<_> = history
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            item.text_content()
                .contains(sampler_turn::OUTPUT_TOKEN_LIMIT_REMINDER)
        })
        .collect();
    assert_eq!(reminders.len(), 1);
    let reminder = reminders[0].0;
    assert!(
        call < result && result < reminder,
        "R20a preservation: response commit then tool result then Length reminder"
    );
    let first_start = call + 1 - responses[0].items.len();
    assert_eq!(
        serde_json::to_value(&history[first_start..=call]).unwrap(),
        serde_json::to_value(&responses[0].items).unwrap()
    );
    assert_eq!(result, call + 1);
    assert_eq!(reminder, result + 1);
    let second_start = history.len() - responses[1].items.len();
    assert_eq!(
        serde_json::to_value(&history[second_start..]).unwrap(),
        serde_json::to_value(&responses[1].items).unwrap()
    );
    assert!(session.actor.pending_skill_reminders.lock().is_empty());
    let body = server.requests().last().unwrap().body.clone().unwrap();
    let messages = body["messages"].as_array().unwrap();
    let result_message = messages
        .iter()
        .position(|message| {
            message.to_string().contains("toolu_r17_length") && message["role"] == "user"
        })
        .unwrap();
    let reminder_message = messages
        .iter()
        .position(|message| {
            message
                .to_string()
                .contains("exceeded the output token limit")
        })
        .unwrap();
    assert!(
        result_message <= reminder_message,
        "R20a preservation: reminder is sent only after the tool results"
    );
    assert!(
        !session
            .directory
            .path()
            .join("native_history/current.json")
            .exists()
    );
    held.finish();
}

#[test]
fn native_history_unleased_messages_length_reminder_follows_tool_results() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, r20a_unleased_messages_reminder());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn r20_metadata_boundaries() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for raw in [
        "{\"nested\\\"key\":[null,true,1.25,\"\\\\\\\"\\n\\u0000\",{\"utf8\":\"é\"}]}",
        "{\"duplicate\":\"\",\"duplicate\":\"\\\\\\\"\"}",
    ] {
        let value: Value = serde_json::from_str(raw).unwrap();
        let encoded = serde_json::to_string(&value).unwrap();
        let wrapped = serde_json::to_vec(&encoded).unwrap();
        let bytes = wrapped.len() as u64;
        assert_eq!(native_encoded_json_string_len(&value, bytes), Ok(bytes));
        assert_eq!(native_json_string_encoded_len(raw, bytes), Ok(bytes));
        assert_eq!(
            native_json_encoded_len(raw, encoded.len() as u64),
            Ok(encoded.len() as u64)
        );
        assert_eq!(
            native_encoded_json_string_len(&value, bytes - 1),
            Err(NativeUnavailable::Capacity)
        );
        assert_eq!(
            native_json_string_encoded_len(raw, bytes - 1),
            Err(NativeUnavailable::Capacity)
        );
    }
    let shrinking = r#"{"duplicate":"discarded","duplicate":"\\\""}"#;
    let normalized: Value = serde_json::from_str(shrinking).unwrap();
    assert_eq!(
        native_json_encoded_len(
            shrinking,
            serde_json::to_vec(&normalized).unwrap().len() as u64
        ),
        Err(NativeUnavailable::Capacity)
    );
    for (padding, fits) in [(2048, true), (100, false)] {
        let mut frames = native_history_frames();
        let terminal = frames.len() - 2;
        let raw = json!({"type":"text","text":"x".repeat(NATIVE_BLOCK_BYTES as usize - padding)});
        assert!(serde_json::to_vec(&raw).unwrap().len() as u64 <= NATIVE_BLOCK_BYTES);
        frames.splice(
            terminal..terminal,
            [
                json!({"type":"content_block_start","index":5,"content_block":raw}),
                json!({"type":"content_block_stop","index":5}),
            ],
        );
        let ordinary = r17_unleased_output(frames.clone(), None).await;
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(frames));
        let session = NativeHistorySession::new(&server).await;
        let outcome = r17_run_primary_turn(&session, "r20-metadata").await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { ref tools_called, .. } if tools_called.is_empty())
        );
        r14_flush_native_session(&session).await;
        let events = session.observed.lock().unwrap();
        let completed: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                xai_grok_sampler::SamplingEvent::Completed { response, .. } => Some(response),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 1);
        assert_eq!(native_response_observation(completed[0]), ordinary);
        drop(events);
        let read = session.actor.chat_state_handle.read_native_history().await;
        assert!(
            read.as_ref().is_ok_and(|value| value.checkpoint.is_some()),
            "R20 metadata: block metadata first refusal retains the acknowledged prefix, not a rejected whole attempt; error={:?}",
            read.as_ref().err()
        );
        let live = read.unwrap().checkpoint.unwrap();
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        );
        let disk = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(live.bytes, disk.bytes);
        assert_eq!(server.messages_request_count(), 1);
        let record: Value = serde_json::from_slice(
            &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
        )
        .unwrap();
        let source = native_blob(session.directory.path(), &record["source"]);
        let ledger = native_blob(session.directory.path(), &record["ledger"]);
        let blocks = source["ordered_blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), if fits { 6 } else { 5 });
        assert!(
            blocks
                .iter()
                .all(|block| block["state"] == "ClosedFaithful")
        );
        assert_eq!(ledger["usage"][0]["observed"]["output_tokens"], 7);
        assert_eq!(ledger["usage"][0]["http_dispatches"], 1);
        if fits {
            assert_eq!(
                native_blob(session.directory.path(), &blocks[5]["block"]),
                raw
            );
            assert_eq!(source["responses"][0]["status"], "Accepted");
        } else {
            assert_eq!(
                source["responses"][0]["status"],
                json!({"PartialTerminal":"Capacity"})
            );
            let marker = ledger["lifecycle"]["terminal"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap();
            assert_eq!(marker["failed_block"], 5);
        }
    }
}

#[test]
fn native_history_capacity_metadata_boundaries_survive_reload() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, r20_metadata_boundaries());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn r21_guard_clock<F: std::future::Future>(
    started: std::time::Instant,
    advanced: &std::cell::Cell<Duration>,
    work: F,
) -> F::Output {
    struct ResumeClock;
    impl Drop for ResumeClock {
        fn drop(&mut self) {
            tokio::time::resume();
        }
    }
    tokio::time::pause();
    let resume = ResumeClock;
    let frozen = tokio::time::Instant::now();
    tokio::pin!(work);
    let output = std::future::poll_fn(|context| {
        assert!(
            started.elapsed() < Duration::from_secs(600),
            "R21d: growth acknowledgement deadline"
        );
        let result = std::future::Future::poll(work.as_mut(), context);
        if result.is_pending() {
            // Park without advancing Tokio time while persistence workers make progress.
            std::thread::sleep(Duration::from_millis(1));
            context.waker().wake_by_ref();
        }
        result
    })
    .await;
    assert_eq!(tokio::time::Instant::now(), frozen + advanced.get());
    drop(resume);
    output
}

async fn r21_guard_growth<F: std::future::Future>(
    started: std::time::Instant,
    work: F,
) -> F::Output {
    r21_guard_clock(started, &std::cell::Cell::new(Duration::ZERO), work).await
}

async fn r21_guard_retry<F: std::future::Future>(
    session: &NativeHistorySession,
    start: usize,
    started: std::time::Instant,
    work: F,
) -> F::Output {
    let advanced = std::cell::Cell::new(Duration::ZERO);
    let backoffs = async {
        let mut cursor = start;
        let mut retries = 0;
        loop {
            let changed = session.observed_changed.notified();
            let observed = {
                let events = session.observed.lock().unwrap();
                let count = events[cursor..]
                    .iter()
                    .filter(|event| {
                        matches!(event, xai_grok_sampler::SamplingEvent::Retrying { .. })
                    })
                    .count();
                cursor = events.len();
                count
            };
            for _ in 0..observed {
                retries += 1;
                assert!(retries <= 2);
                // FIFO observation of Retrying follows the prior evidence's disk acknowledgement.
                session.actor.chat_state_handle.get_conversation().await;
                let step = Duration::from_secs(5);
                advanced.set(advanced.get() + step);
                tokio::time::advance(step).await;
            }
            changed.await;
        }
    };
    r21_guard_clock(started, &advanced, async {
        tokio::select! {
            result = work => result,
            () = backoffs => unreachable!(),
        }
    })
    .await
}

async fn r21d_grow_active(
    session: &NativeHistorySession,
    server: &MockInferenceServer,
    frames: &[Value],
    started: std::time::Instant,
) -> Arc<xai_chat_state::persistence::native::NativeCheckpoint> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut growth_frames = frames.to_vec();
    let terminal = growth_frames.len() - 2;
    let extra = (5..NATIVE_RESPONSE_BLOCKS as u32).flat_map(|index| {
        [
            json!({"type":"content_block_start","index":index,
                "content_block":{"type":"text","text":"growth"}}),
            json!({"type":"content_block_stop","index":index}),
        ]
    });
    growth_frames.splice(terminal..terminal, extra);
    let ordinary = r17_unleased_output(growth_frames.clone(), None).await;
    let checkpoint = r21_guard_growth(started, async {
        let mut previous: Option<Arc<xai_chat_state::persistence::native::NativeCheckpoint>> = None;
        for ordinal in 1..=NATIVE_SOURCE_RESPONSES {
            let native_turn = session.actor.current_turn_number.get();
            session
                .native_ended
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let start = session.observed.lock().unwrap().len();
            server.enqueue_response("/v1/messages", native_history_script(growth_frames.clone()));
            assert!(
                matches!(r17_run_primary_turn(session, "r21d-growth").await,
                TurnOutcome::Completed { ref tools_called, .. } if tools_called.is_empty())
            );
            let attempts = {
                let events = session.observed.lock().unwrap();
                assert_eq!(
                    r18_terminal_observation(&events[start..]),
                    vec![json!({"completed":ordinary})],
                    "R21d: setup preserves the unleased primary outcome"
                );
                events[start..]
                    .iter()
                    .filter_map(|event| match event {
                        xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                            evidence: NativeEvidenceEvent::Attempt(attempt),
                            ..
                        } => Some(attempt.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            if attempts.is_empty() {
                r14_flush_native_session(session).await;
                let checkpoint = session
                    .actor
                    .chat_state_handle
                    .read_native_history()
                    .await
                    .unwrap()
                    .checkpoint
                    .unwrap();
                let old = previous.expect("R11: capacity refusal follows an acknowledged capture");
                assert_eq!(checkpoint.record.generation, old.record.generation);
                assert_eq!(checkpoint.bytes, old.bytes, "R11: refusal preserves the checkpoint");
                assert_eq!(
                    std::fs::read(session.directory.path().join("native_history/current.json"))
                        .unwrap(),
                    old.bytes.as_ref()
                );
                let request = session.observed.lock().unwrap()[start..]
                    .iter()
                    .find_map(|event| match event {
                        xai_grok_sampler::SamplingEvent::Completed { request_id, .. } => {
                            Some(request_id.as_str().to_owned())
                        }
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(
                    session
                        .actor
                        .chat_state_handle
                        .begin_native_primary_capture(
                            checkpoint.record.lineage.id.clone(),
                            request,
                            native_turn,
                            None,
                        )
                        .await
                        .err(),
                    Some(NativeUnavailable::Capacity),
                    "R11: the same primary admission reports Capacity"
                );
                eprintln!(
                    "R11 growth helper=r21d_grow_active admitted={} refused_ordinal={ordinal} reason=Capacity",
                    ordinal - 1
                );
                return checkpoint;
            }
            r21a_native_ack(session).await;
            assert_eq!(attempts.len(), 1);
            assert_eq!(attempts[0].status, NativeResponseStatus::Accepted);
            assert_eq!(attempts[0].blocks.len() as u64, NATIVE_RESPONSE_BLOCKS);
            let read = session.actor.chat_state_handle.read_native_history().await;
            assert!(
                read.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
                "R21: every admitted primary generation must survive its physical-copy charge; ordinal={ordinal}, error={:?}",
                read.as_ref().err()
            );
            let checkpoint = read.unwrap().checkpoint.unwrap();
            assert_eq!(checkpoint.source.responses.len() as u64, ordinal);
            assert_eq!(checkpoint.ledger.usage.len() as u64, ordinal);
            assert_eq!(
                checkpoint.source.ordered_blocks.len() as u64,
                ordinal * NATIVE_RESPONSE_BLOCKS
            );
            assert_eq!(server.messages_request_count() as u64, ordinal);
            let remaining = NATIVE_ACTIVE_BYTES - checkpoint.record.capacity["active_bytes"];
            let copy = checkpoint.record.active.byte_len;
            // Leave the last admissible five-block capture to the boundary probe.
            if remaining <= copy * 4 {
                eprintln!("R11 growth helper=r21d_grow_active admitted={ordinal} reason=active_threshold");
                return checkpoint;
            }
            previous = Some(checkpoint);
        }
        panic!("R21d: maximal linked responses must reach the active copy boundary");
    })
    .await;
    eprintln!(
        "R21d growth witness=generation elapsed_ms={} generations={} blocks_per_response={}",
        started.elapsed().as_millis(),
        checkpoint.record.generation,
        NATIVE_RESPONSE_BLOCKS
    );
    checkpoint
}

async fn r21_generation_boundary() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut frames = native_history_frames();
    frames[9]["delta"]["partial_json"] = json!({"query":"\\\"".repeat(32)}).to_string().into();
    let ordinary = r17_unleased_output(frames.clone(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    let session = NativeHistorySession::new(&server).await;
    let growth_started = std::time::Instant::now();
    let grown = r21d_grow_active(&session, &server, &frames, growth_started).await;
    r21_guard_growth(growth_started, async {
        let growth_admitted = grown.source.responses.len() as u64;
        assert_eq!(
            grown.record.generation,
            growth_admitted * 2,
            "R12: each accepted primary seals source and resolution generations"
        );
        let first_boundary = server.messages_request_count() as u64 + 1;
        let growth_refused = first_boundary == growth_admitted + 2;
        assert!(first_boundary == growth_admitted + 1 || growth_refused);
        let mut previous = Some(grown);
        let mut refused = false;
        let mut last_admitted_ordinal = (!growth_refused).then_some(first_boundary - 1);
        for ordinal in first_boundary..=NATIVE_SOURCE_RESPONSES {
            let native_turn = session.actor.current_turn_number.get();
            session
                .native_ended
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let start = session.observed.lock().unwrap().len();
            server.enqueue_response("/v1/messages", native_history_script(frames.clone()));
            let admitted = growth_admitted + ordinal - first_boundary;
            let work = async {
                assert!(
                    matches!(r17_run_primary_turn(&session, "r21-generation").await,
                    TurnOutcome::Completed { ref tools_called, .. } if tools_called.is_empty())
                );
                let attempts = {
                    let events = session.observed.lock().unwrap();
                    assert_eq!(
                        r18_terminal_observation(&events[start..]),
                        vec![json!({"completed":ordinary})],
                        "R21: passive admission preserves the ordinary primary outcome"
                    );
                    events[start..]
                        .iter()
                        .filter_map(|event| match event {
                            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                                evidence: NativeEvidenceEvent::Attempt(attempt),
                                ..
                            } => Some(attempt.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                };
                if !attempts.is_empty() {
                    loop {
                        let notified = session.native_end_processed.notified();
                        if session
                            .native_ended
                            .load(std::sync::atomic::Ordering::SeqCst)
                        {
                            break;
                        }
                        tokio::time::timeout(NATIVE_TIMEOUT, notified)
                            .await
                            .unwrap();
                    }
                }
                r14_flush_native_session(&session).await;
                attempts
            };
            let attempts = work.await;
            let read = session.actor.chat_state_handle.read_native_history().await;
            assert!(
                read.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
                "R21: every admitted primary generation must survive its physical-copy charge; ordinal={ordinal}, error={:?}",
                read.as_ref().err()
            );
            let checkpoint = read.unwrap().checkpoint.unwrap();
            let current =
                std::fs::read(session.directory.path().join("native_history/current.json")).unwrap();
            assert_eq!(current.as_slice(), checkpoint.bytes.as_ref());
            if attempts.is_empty() {
                assert!(
                    last_admitted_ordinal == Some(ordinal - 1)
                        || (ordinal == first_boundary && growth_refused),
                    "R12: refusal follows an acknowledged admission or measured growth refusal"
                );
                let old = previous
                    .as_ref()
                    .expect("a real lineage must precede capacity refusal");
                assert_eq!(old.record.generation, admitted * 2);
                assert_eq!(
                    checkpoint.bytes, old.bytes,
                    "R21: refusal keeps every earlier generation"
                );
                let request = session.observed.lock().unwrap()[start..]
                    .iter()
                    .find_map(|event| match event {
                        xai_grok_sampler::SamplingEvent::Completed { request_id, .. } => {
                            Some(request_id.as_str().to_owned())
                        }
                        _ => None,
                    })
                    .unwrap();
                assert!(
                    matches!(
                        session
                            .actor
                            .chat_state_handle
                            .begin_native_primary_capture(
                                checkpoint.record.lineage.id.clone(),
                                request.clone(),
                                native_turn,
                                None,
                            )
                            .await,
                        Err(NativeUnavailable::Capacity)
                    ),
                    "R21: the next lease is refused at admission"
                );
                let legacy = session
                    .actor
                    .chat_state_handle
                    .begin_native_capture(
                        checkpoint.record.lineage.id.clone(),
                        request,
                        native_turn,
                    )
                    .await;
                eprintln!(
                    "R13 legacy admission control={:?}",
                    legacy.as_ref().map(|_| "admitted")
                );
                if let Ok(lease) = legacy {
                    lease.finish();
                }
                let source_seal: NativeSearchHistoryV1 = serde_json::from_value(native_blob(
                    session.directory.path(),
                    &serde_json::to_value(checkpoint.record.previous_checkpoint.as_ref().unwrap())
                        .unwrap(),
                ))
                .unwrap();
                assert_eq!(checkpoint.record.generation, source_seal.generation + 1);
                assert_eq!(checkpoint.record.source, source_seal.source);
                let candidates = [
                    (
                        "source",
                        NATIVE_SOURCE_BYTES
                            .saturating_sub(checkpoint.record.capacity["source_bytes"])
                            .saturating_sub(checkpoint.record.source.byte_len),
                    ),
                    (
                        "active",
                        NATIVE_ACTIVE_BYTES
                            .saturating_sub(checkpoint.record.capacity["active_bytes"])
                            .saturating_sub(source_seal.active.byte_len)
                            .saturating_sub(checkpoint.record.active.byte_len),
                    ),
                    (
                        "ledger",
                        NATIVE_LEDGER_BYTES
                            .saturating_sub(checkpoint.record.capacity["ledger_bytes"])
                            .saturating_sub(source_seal.ledger.byte_len)
                            .saturating_sub(checkpoint.record.ledger.byte_len),
                    ),
                    (
                        "control",
                        NATIVE_CONTROL_BYTES
                            .saturating_sub(checkpoint.record.capacity["control_bytes"]),
                    ),
                ];
                let binding = candidates
                    .into_iter()
                    .min_by_key(|(_, bytes)| *bytes)
                    .unwrap();
                assert_eq!(
                    binding.0, "active",
                    "R21: this lineage binds the active partition"
                );
                eprintln!(
                    "R21 binding={} retained_generations={} remaining={} source={} active={} ledger={} control={}",
                    binding.0,
                    checkpoint.record.generation,
                    binding.1,
                    checkpoint.record.capacity["source_bytes"],
                    checkpoint.record.capacity["active_bytes"],
                    checkpoint.record.capacity["ledger_bytes"],
                    checkpoint.record.capacity["control_bytes"]
                );
                let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                    session.directory.path().to_path_buf(),
                );
                let disk = adapter
                    .read_native_history(&session.actor.session_info)
                    .await
                    .unwrap()
                    .checkpoint
                    .unwrap();
                assert_eq!(disk.bytes, checkpoint.bytes);
                let record: Value = serde_json::from_slice(&current).unwrap();
                let source = native_blob(session.directory.path(), &record["source"]);
                let ledger = native_blob(session.directory.path(), &record["ledger"]);
                assert_eq!(
                    source["responses"].as_array().unwrap().len() as u64,
                    admitted
                );
                assert_eq!(
                    ledger["usage"].as_array().unwrap().len() as u64,
                    admitted
                );
                let last = source["responses"].as_array().unwrap().last().unwrap();
                assert_eq!(last["status"], "Accepted");
                assert_eq!(last["stream_complete"], true);
                assert_eq!(last["source_stop_reason"], "end_turn");
                let usage = ledger["usage"].as_array().unwrap().last().unwrap();
                assert_eq!(usage["observed"]["input_tokens"], 11);
                assert_eq!(usage["observed"]["output_tokens"], 7);
                assert_eq!(usage["http_dispatches"], 1);
                let full = adapter
                    .load_session(&session.actor.session_info)
                    .await
                    .unwrap();
                let light = adapter
                    .load_session_without_updates(&session.actor.session_info)
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(&full.chat_history).unwrap(),
                    serde_json::to_value(&light.chat_history).unwrap()
                );
                disk.matches_history(&full.chat_history).unwrap();
                assert_eq!(server.messages_request_count() as u64, ordinal);
                eprintln!(
                    "R12 generation boundary growth_admitted={growth_admitted} boundary_admitted={} checkpoint_generation={} reason=Capacity",
                    ordinal - first_boundary,
                    checkpoint.record.generation
                );
                refused = true;
                break;
            }
            assert_eq!(attempts.len(), 1);
            assert_eq!(
                attempts[0].status,
                NativeResponseStatus::Accepted,
                "R21: the last admissible small capture is retained in full"
            );
            assert_eq!(attempts[0].blocks.len(), 5);
            assert_eq!(checkpoint.source.responses.len() as u64, admitted + 1);
            assert_eq!(checkpoint.ledger.usage.len() as u64, admitted + 1);
            assert_eq!(checkpoint.record.generation, (admitted + 1) * 2);
            last_admitted_ordinal = Some(ordinal);
            previous = Some(checkpoint);
        }
        assert!(
            refused,
            "R21: the real contract byte budget stops this lineage at admission"
        );
    })
    .await;
}

#[test]
fn native_history_next_generation_is_funded_before_admission() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, r21_generation_boundary());
        })
        .unwrap()
        .join()
        .unwrap();
}

fn r21a_partial_frames(pairs: u32, padding: usize) -> Vec<Value> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    assert!(u64::from(pairs) * 2 <= NATIVE_RESPONSE_BLOCKS);
    let mut frames = vec![native_history_frames()[0].clone()];
    for pair in 0..pairs {
        let id = format!("srvtoolu_r21a_{pair}_{}", "x".repeat(padding));
        let call = json!({"type":"server_tool_use","id":id,"name":"tool_search_tool_regex","input":{"query":"account"}});
        let result = json!({"type":"tool_search_tool_result","tool_use_id":id,
            "content":{"type":"tool_search_tool_search_result","tool_references":[]}});
        for (index, block) in [(pair * 2, call), (pair * 2 + 1, result)] {
            assert!(native_encoded_len(&block, NATIVE_BLOCK_BYTES).is_ok());
            frames.push(json!({"type":"content_block_start","index":index,"content_block":block}));
            frames.push(json!({"type":"content_block_stop","index":index}));
        }
    }
    frames.push(
        json!({"type":"message_delta","delta":{},"usage":{"input_tokens":11,"output_tokens":7}}),
    );
    frames.push(json!({"type":"error","error":{"type":"invalid_request_error","message":"native fixture stream failed"}}));
    frames
}

async fn r21a_native_ack(session: &NativeHistorySession) {
    loop {
        let notified = session.native_end_processed.notified();
        if session
            .native_ended
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            break;
        }
        tokio::time::timeout(NATIVE_TIMEOUT, notified)
            .await
            .unwrap();
    }
    r14_flush_native_session(session).await;
}

#[derive(Clone, Copy, Debug)]
enum NativeRetryBoundary {
    Fit,
    Refusal,
}

async fn r21a_grow_ledger(
    session: &NativeHistorySession,
    server: &MockInferenceServer,
    boundary: NativeRetryBoundary,
) -> Arc<xai_chat_state::persistence::native::NativeCheckpoint> {
    let started = std::time::Instant::now();
    let checkpoint =
        r21_guard_growth(started, r21a_grow_ledger_inner(session, server, boundary)).await;
    eprintln!(
        "R21d growth witness=terminal elapsed_ms={} generations={} blocks_per_response={} boundary={boundary:?}",
        started.elapsed().as_millis(),
        checkpoint.record.generation,
        xai_grok_sampling_types::conversation::native_search_history::NATIVE_RESPONSE_BLOCKS
    );
    checkpoint
}

async fn r21a_grow_ledger_inner(
    session: &NativeHistorySession,
    server: &MockInferenceServer,
    boundary: NativeRetryBoundary,
) -> Arc<xai_chat_state::persistence::native::NativeCheckpoint> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut config = session
        .actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .unwrap();
    config.max_retries = Some(0);
    session
        .actor
        .chat_state_handle
        .update_sampling_config(config);
    let frames = r21a_partial_frames((NATIVE_RESPONSE_BLOCKS / 2) as u32, 6451);
    for ordinal in 1..=NATIVE_SOURCE_RESPONSES {
        session
            .native_ended
            .store(false, std::sync::atomic::Ordering::SeqCst);
        server.enqueue_response("/v1/messages", native_history_script(frames.clone()));
        let started = std::time::Instant::now();
        assert!(session.sample_outcome().await.is_err());
        r21a_native_ack(session).await;
        let read = session.actor.chat_state_handle.read_native_history().await;
        assert!(
            read.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
            "R21a growth: acknowledged generations remain readable; ordinal={ordinal}, error={:?}",
            read.as_ref().err()
        );
        let checkpoint = read.unwrap().checkpoint.unwrap();
        let remaining = NATIVE_LEDGER_BYTES - checkpoint.record.capacity["ledger_bytes"];
        let copy = checkpoint.record.ledger.byte_len;
        assert_eq!(checkpoint.record.generation, ordinal);
        assert_eq!(checkpoint.source.responses.len() as u64, ordinal);
        assert_eq!(
            checkpoint.source.ordered_blocks.len() as u64,
            ordinal * NATIVE_RESPONSE_BLOCKS
        );
        assert_eq!(
            checkpoint.ledger.groups.len() as u64,
            ordinal * NATIVE_RESPONSE_BLOCKS / 2
        );
        assert!(checkpoint.active.view_links.is_empty());
        assert_eq!(server.messages_request_count() as u64, ordinal);
        eprintln!(
            "R21a growth generation={ordinal} ledger={} copy={copy} remaining={remaining} ack_ms={}",
            checkpoint.record.capacity["ledger_bytes"],
            started.elapsed().as_millis()
        );
        let copies = match boundary {
            NativeRetryBoundary::Fit => 4,
            NativeRetryBoundary::Refusal => 3,
        };
        if remaining < copy * copies {
            return checkpoint;
        }
    }
    panic!("R21a: real append growth must reach the ledger copy boundary");
}

async fn r21h_unleased_retry(first: Vec<Value>, second: Vec<Value>) -> Vec<Value> {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(first));
    server.enqueue_response("/v1/messages", native_history_script(second));
    let config = xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_retries: Some(2),
        max_completion_tokens: Some(4096),
        ..Default::default()
    };
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let sampler = xai_grok_sampler::SamplerActor::spawn(
        config.clone(),
        xai_grok_sampler::RetryPolicy {
            max_retries: 2,
            ..Default::default()
        },
        events,
    );
    let result = tokio::time::timeout(
        NATIVE_TIMEOUT,
        sampler.submit_and_collect_with_config(
            xai_grok_sampler::RequestId::random(),
            xai_grok_sampling_types::ConversationRequest {
                items: vec![ConversationItem::user("find the account")],
                ..Default::default()
            },
            config,
        ),
    )
    .await
    .unwrap();
    assert!(result.result.is_err());
    let mut observed = Vec::new();
    while let Ok(event) = received.try_recv() {
        assert!(!matches!(
            event,
            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence { .. }
        ));
        observed.push(event);
    }
    assert_eq!(server.messages_request_count(), 2);
    r21e_ordinary_events(&observed)
}

async fn r21_terminal_generation_boundary(usage_only: bool, boundary: NativeRetryBoundary) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let started = std::time::Instant::now();
    let server = MockInferenceServer::start().await.unwrap();
    let session = NativeHistorySession::with_retries(&server, 2).await;
    let before = r21a_grow_ledger(&session, &server, boundary).await;
    let mut config = session
        .actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .unwrap();
    config.max_retries = Some(2);
    session
        .actor
        .chat_state_handle
        .update_sampling_config(config);
    let remaining = NATIVE_LEDGER_BYTES - before.record.capacity["ledger_bytes"];
    let copies = before.record.ledger.byte_len;
    match boundary {
        NativeRetryBoundary::Fit => {
            assert_eq!(before.record.generation, 5);
            assert!(
                remaining > copies * 3 && remaining < copies * 4,
                "R21h: FIT funds two generation copies and their worst-case terminal reserve; remaining={remaining}, copies={copies}"
            );
        }
        NativeRetryBoundary::Refusal => {
            assert_eq!(before.record.generation, 6);
            assert!(
                remaining > copies * 2 && remaining - copies * 2 < copies / 32,
                "R21h: REFUSAL funds the first generation and terminal reserve, not the retry copy; remaining={remaining}, copies={copies}"
            );
        }
    }
    let first = r21a_partial_frames(1, 0);
    let second = if usage_only {
        r21a_partial_frames(0, 0)
    } else {
        r21a_partial_frames(1, (copies / 8).min(NATIVE_BLOCK_BYTES / 2) as usize)
    };
    let ordinary = r21h_unleased_retry(first.clone(), second.clone()).await;
    server.enqueue_response("/v1/messages", native_history_script(first));
    server.enqueue_response("/v1/messages", native_history_script(second));
    session
        .native_ended
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let start = session.observed.lock().unwrap().len();
    r21_guard_retry(&session, start, started, async {
        assert!(
            session.sample_outcome().await.is_err(),
            "R21a: the original final stream error is preserved"
        );
        r21a_native_ack(&session).await;
        let attempts = {
            let events = session.observed.lock().unwrap();
            let current = &events[start..];
            assert_eq!(
                r21e_ordinary_events(current),
                ordinary,
                "R21h: copy admission preserves the unleased retry outcome"
            );
            assert_eq!(
                current
                    .iter()
                    .filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Retrying { .. }))
                    .count(),
                1
            );
            assert_eq!(
                current
                    .iter()
                    .filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Failed { .. }))
                    .count(),
                1
            );
            assert!(
                !current
                    .iter()
                    .any(|event| matches!(event, xai_grok_sampler::SamplingEvent::Completed { .. }))
            );
            current
                .iter()
                .filter_map(|event| match event {
                    xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                        request_id,
                        lease,
                        evidence: NativeEvidenceEvent::Attempt(attempt),
                    } => Some((request_id.clone(), lease.clone(), attempt.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let retained = match boundary {
            NativeRetryBoundary::Fit => {
                assert_eq!(
                    attempts.len(),
                    2,
                    "R21a: both retry attempts retain their terminal/usage envelope"
                );
                assert_eq!(
                    attempts[0].0, attempts[1].0,
                    "R21a: retries keep the same request"
                );
                assert!(
                    attempts[0].1.same_lease(&attempts[1].1),
                    "R21a: the second generation consumes the same lease"
                );
                assert_eq!((attempts[0].2.attempt, attempts[1].2.attempt), (1, 2));
                assert!(attempts[1].1.charged().unwrap() >= copies);
                assert!(attempts[1].1.charged().unwrap() <= attempts[1].1.ceiling().unwrap());
                2
            }
            NativeRetryBoundary::Refusal => {
                assert_eq!(
                    attempts.len(),
                    1,
                    "R21h: refusal emits no envelope for the unfunded retry"
                );
                assert_eq!(attempts[0].2.attempt, 1);
                assert_eq!(
                    attempts[0].1.reserve(0),
                    Err(NativeUnavailable::Capacity),
                    "R21h: the refused retry reports capacity unavailability"
                );
                1
            }
        };
        for (_, _, attempt) in &attempts {
            assert!(attempt.admitted);
            assert!(!attempt.stream_complete);
            assert!(matches!(
                attempt.status,
                NativeResponseStatus::PartialTerminal(_)
            ));
            assert_eq!(attempt.http_dispatches, 1);
            assert_eq!(attempt.usage["input_tokens"], 11);
            assert_eq!(attempt.usage["output_tokens"], 7);
        }
        if usage_only && matches!(boundary, NativeRetryBoundary::Fit) {
            assert!(attempts[1].2.blocks.is_empty());
        }
        let current = session.actor.chat_state_handle.read_native_history().await;
        assert!(
            current.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
            "R21a: terminal/usage generation must seal within its copy reservation; remaining={remaining}, copies={copies}, error={:?}",
            current.as_ref().err()
        );
        let checkpoint = current.unwrap().checkpoint.unwrap();
        assert_eq!(
            checkpoint.record.generation,
            before.record.generation + retained as u64
        );
        assert_eq!(
            checkpoint.ledger.usage.len(),
            before.ledger.usage.len() + retained
        );
        assert_eq!(
            checkpoint.source.responses.len(),
            before.source.responses.len() + retained
        );
        assert!(
            checkpoint
                .source
                .ordered_blocks
                .starts_with(&before.source.ordered_blocks)
        );
        assert!(
            checkpoint
                .source
                .responses
                .starts_with(&before.source.responses)
        );
        assert!(checkpoint.ledger.usage.starts_with(&before.ledger.usage));
        assert_eq!(checkpoint.active, before.active);
        assert_eq!(
            server.messages_request_count() as u64,
            before.record.generation + 2
        );
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        );
        let disk = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(disk.bytes, checkpoint.bytes);
        let record: Value = serde_json::from_slice(
            &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
        )
        .unwrap();
        let source = native_blob(session.directory.path(), &record["source"]);
        let ledger = native_blob(session.directory.path(), &record["ledger"]);
        let responses = source["responses"].as_array().unwrap();
        let usage = ledger["usage"].as_array().unwrap();
        assert_eq!(responses.len(), before.source.responses.len() + retained);
        assert_eq!(usage.len(), before.ledger.usage.len() + retained);
        for (index, (_, lease, attempt)) in attempts.iter().enumerate() {
            let offset = before.source.responses.len() + index;
            assert_eq!(responses[offset]["lease"], lease.ordinal());
            assert_eq!(responses[offset]["attempt"], attempt.attempt);
            assert!(responses[offset]["status"].get("PartialTerminal").is_some());
            assert_eq!(
                usage[offset]["observed"],
                serde_json::to_value(&attempt.usage).unwrap()
            );
            assert_eq!(usage[offset]["http_dispatches"], 1);
            assert!(
                ledger["lifecycle"]["terminal"]
                    .get(format!("{}:{}", lease.request(), attempt.attempt))
                    .is_some()
            );
        }
        let full = adapter
            .load_session(&session.actor.session_info)
            .await
            .unwrap();
        let light = adapter
            .load_session_without_updates(&session.actor.session_info)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        disk.matches_history(&full.chat_history).unwrap();
        eprintln!(
            "R21h terminal binding=ledger boundary={boundary:?} usage_only={usage_only} before={} after={} remaining={remaining} copies={copies} alone_ms={}",
            before.record.generation,
            checkpoint.record.generation,
            started.elapsed().as_millis()
        );
    })
    .await;
}

#[test]
#[serial_test::serial]
fn native_history_terminal_generation_copies_are_reserved() {
    let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async {
                r21_terminal_generation_boundary(true, NativeRetryBoundary::Fit).await;
                r21_terminal_generation_boundary(false, NativeRetryBoundary::Fit).await;
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
#[serial_test::serial]
fn native_history_terminal_generation_copy_refusal_preserves_retry() {
    let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async {
                r21_terminal_generation_boundary(true, NativeRetryBoundary::Refusal).await;
                r21_terminal_generation_boundary(false, NativeRetryBoundary::Refusal).await;
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

fn r21e_ordinary_events(events: &[xai_grok_sampler::SamplingEvent]) -> Vec<Value> {
    events.iter().filter_map(|event| match event {
        xai_grok_sampler::SamplingEvent::Completed { response, .. } =>
            Some(json!({"completed":native_response_observation(response)})),
        xai_grok_sampler::SamplingEvent::Failed { error, .. } => Some(json!({"failed":error})),
        xai_grok_sampler::SamplingEvent::Retrying { attempt, max_retries, kind, reason, .. } =>
            Some(json!({"retry":{"attempt":attempt,"max_retries":max_retries,"kind":kind,"reason":reason}})),
        _ => None,
    }).collect()
}

fn r21e_enqueue_boundary(server: &MockInferenceServer, init_failure: bool) {
    for pairs in [1, 0] {
        server.enqueue_response(
            "/v1/messages",
            native_history_script(r21a_partial_frames(pairs, 0)),
        );
    }
    server.enqueue_response("/v1/messages", if init_failure {
        ScriptedResponse::json(503, json!({"error":{"type":"server_error","message":"native fixture initialization failed"}}))
    } else {
        native_history_script(native_history_frames())
    });
}

async fn r21e_unleased_retry(init_failure: bool) -> Vec<Value> {
    let server = MockInferenceServer::start().await.unwrap();
    r21e_enqueue_boundary(&server, init_failure);
    let config = xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_retries: Some(3),
        max_completion_tokens: Some(4096),
        ..Default::default()
    };
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let sampler = xai_grok_sampler::SamplerActor::spawn(
        config.clone(),
        xai_grok_sampler::RetryPolicy {
            max_retries: 3,
            ..Default::default()
        },
        events,
    );
    let result = tokio::time::timeout(
        NATIVE_TIMEOUT,
        sampler.submit_and_collect_with_config(
            xai_grok_sampler::RequestId::random(),
            xai_grok_sampling_types::ConversationRequest {
                items: vec![ConversationItem::user("find the account")],
                ..Default::default()
            },
            config,
        ),
    )
    .await
    .unwrap();
    assert_eq!(result.result.is_err(), init_failure);
    let mut observed = Vec::new();
    while let Ok(event) = received.try_recv() {
        observed.push(event);
    }
    assert_eq!(server.messages_request_count(), 3);
    assert_eq!(
        observed
            .iter()
            .filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Retrying { .. }))
            .count(),
        2
    );
    r21e_ordinary_events(&observed)
}

async fn r21e_unfunded_retry_boundary(init_failure: bool) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let started = std::time::Instant::now();
    let ordinary = r21e_unleased_retry(init_failure).await;
    let server = MockInferenceServer::start().await.unwrap();
    let session = NativeHistorySession::with_retries(&server, 3).await;
    let before = r21a_grow_ledger(&session, &server, NativeRetryBoundary::Fit).await;
    let remaining = NATIVE_LEDGER_BYTES - before.record.capacity["ledger_bytes"];
    let copy = before.record.ledger.byte_len;
    assert_eq!(before.record.generation, 5);
    assert!(
        remaining > copy * 3 && remaining < copy * 4,
        "R21h: the real ledger boundary funds two generations and terminal reserve but not a third generation"
    );
    let mut config = session
        .actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .unwrap();
    config.max_retries = Some(3);
    session
        .actor
        .chat_state_handle
        .update_sampling_config(config);
    r21e_enqueue_boundary(&server, init_failure);
    session
        .native_ended
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let start = session.observed.lock().unwrap().len();
    r21_guard_retry(&session, start, started, async {
        let result = session.sample_outcome().await;
        assert_eq!(result.is_err(), init_failure);
        r21a_native_ack(&session).await;
        let events = session.observed.lock().unwrap()[start..].to_vec();
        assert_eq!(
            r21e_ordinary_events(&events),
            ordinary,
            "R21e: capture exhaustion preserves the ordinary retry classification, terminal and output"
        );
        assert_eq!(
            server.messages_request_count() as u64,
            before.record.generation + 3
        );
        let read = session.actor.chat_state_handle.read_native_history().await;
        assert!(
            read.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
            "R21e: unfunded retry must not append Capacity or invalidate prior acknowledged history; error={:?}",
            read.as_ref().err()
        );
        let checkpoint = read.unwrap().checkpoint.unwrap();
        assert_eq!(
            checkpoint.record.generation,
            before.record.generation + 2,
            "R21e: the third ordinary attempt creates no native generation"
        );
        let attempts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                    lease,
                    evidence: NativeEvidenceEvent::Attempt(attempt),
                    ..
                } => Some((lease, attempt)),
                _ => None,
            })
            .collect();
        assert_eq!(
            attempts.len(),
            2,
            "R21e: no unfunded envelope enters native persistence"
        );
        assert!(attempts[0].0.same_lease(attempts[1].0));
        assert_eq!((attempts[0].1.attempt, attempts[1].1.attempt), (1, 2));
        assert_eq!(
            attempts[1].0.reserve(0),
            Err(NativeUnavailable::Capacity),
            "R21e: further capture reports its bounded capacity reason"
        );
        assert_eq!(
            checkpoint.source.responses.len(),
            before.source.responses.len() + 2
        );
        assert!(
            checkpoint
                .source
                .responses
                .starts_with(&before.source.responses)
        );
        assert_eq!(checkpoint.ledger.usage.len(), before.ledger.usage.len() + 2);
        assert!(checkpoint.ledger.usage.starts_with(&before.ledger.usage));
        assert_eq!(checkpoint.active, before.active);
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        );
        let disk = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(disk.bytes, checkpoint.bytes);
        let record: Value = serde_json::from_slice(
            &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
        )
        .unwrap();
        let source = native_blob(session.directory.path(), &record["source"]);
        let ledger = native_blob(session.directory.path(), &record["ledger"]);
        for (index, (lease, attempt)) in attempts.iter().enumerate() {
            let offset = before.source.responses.len() + index;
            assert_eq!(source["responses"][offset]["attempt"], attempt.attempt);
            assert!(
                source["responses"][offset]["status"]
                    .get("PartialTerminal")
                    .is_some()
            );
            assert_eq!(
                ledger["usage"][offset]["observed"],
                serde_json::to_value(&attempt.usage).unwrap()
            );
            assert_eq!(ledger["usage"][offset]["http_dispatches"], 1);
            assert!(
                ledger["lifecycle"]["terminal"]
                    .get(format!("{}:{}", lease.request(), attempt.attempt))
                    .is_some()
            );
        }
        let full = adapter
            .load_session(&session.actor.session_info)
            .await
            .unwrap();
        let light = adapter
            .load_session_without_updates(&session.actor.session_info)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        disk.matches_history(&full.chat_history).unwrap();
        eprintln!(
            "R21e boundary binding=ledger init_failure={init_failure} before={} after={} remaining={} copy={}",
            before.record.generation, checkpoint.record.generation, remaining, copy
        );
    })
    .await;
}

#[test]
#[serial_test::serial]
fn native_history_unfunded_retry_preserves_acknowledged_generation() {
    let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async {
                r21e_unfunded_retry_boundary(false).await;
                r21e_unfunded_retry_boundary(true).await;
            });
        })
        .unwrap()
        .join()
        .unwrap();
}

fn r21f_mixed_frames() -> Vec<Value> {
    let mut frames = native_history_frames();
    let terminal = frames.len() - 2;
    frames[terminal]["delta"]["stop_reason"] = json!("tool_use");
    frames.splice(
        terminal..terminal,
        [
            json!({"type":"content_block_start","index":5,"content_block":{
            "type":"tool_use","id":"toolu_r21f","name":"read_file","input":{"path":"account"}}}),
            json!({"type":"content_block_stop","index":5}),
        ],
    );
    frames
}

async fn r21f_mixed_boundary() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let frames = r21f_mixed_frames();
    let ordinary = r17_unleased_output(frames.clone(), None).await;
    let growth_ordinary = r17_unleased_output(native_history_frames(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    let session = NativeHistorySession::new(&server).await;
    let started = std::time::Instant::now();
    let grown = r21d_grow_active(&session, &server, &native_history_frames(), started).await;
    let before = r21_guard_growth(started, async {
        let mut checkpoint = grown;
        for ordinal in 1..=NATIVE_SOURCE_RESPONSES {
            let native_turn = session.actor.current_turn_number.get();
            let remaining = NATIVE_ACTIVE_BYTES - checkpoint.record.capacity["active_bytes"];
            if remaining <= checkpoint.record.active.byte_len * 2 {
                eprintln!(
                    "R11 growth helper=r21f admitted_total={} admitted_stage={} reason=active_threshold",
                    checkpoint.source.responses.len(),
                    ordinal - 1
                );
                return checkpoint;
            }
            session
                .native_ended
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let start = session.observed.lock().unwrap().len();
            server.enqueue_response(
                "/v1/messages",
                native_history_script(native_history_frames()),
            );
            session.sample().await;
            let events = session.observed.lock().unwrap()[start..].to_vec();
            assert_eq!(
                r18_terminal_observation(&events),
                vec![json!({"completed":growth_ordinary})],
                "R11: boundary growth preserves the unleased ordinary outcome"
            );
            let evidence = events
                .iter()
                .any(|event| {
                    matches!(
                        event,
                        xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                            evidence: NativeEvidenceEvent::Attempt(_),
                            ..
                        }
                    )
                });
            if evidence {
                r21a_native_ack(&session).await;
            }
            let next = session
                .actor
                .chat_state_handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            if !evidence {
                assert_eq!(
                    next.bytes, checkpoint.bytes,
                    "R21f: setup admission refusal keeps its completed lineage"
                );
                assert_eq!(next.record.generation, checkpoint.record.generation);
                assert_eq!(
                    std::fs::read(session.directory.path().join("native_history/current.json"))
                        .unwrap(),
                    checkpoint.bytes.as_ref()
                );
                let request = events
                    .iter()
                    .find_map(|event| match event {
                        xai_grok_sampler::SamplingEvent::Completed { request_id, .. } => {
                            Some(request_id.as_str().to_owned())
                        }
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(
                    session
                        .actor
                        .chat_state_handle
                        .begin_native_capture(
                            checkpoint.record.lineage.id.clone(),
                            request,
                            native_turn,
                        )
                        .await
                        .err(),
                    Some(NativeUnavailable::Capacity),
                    "R11: the same boundary admission reports Capacity"
                );
                eprintln!(
                    "R11 growth helper=r21f admitted_total={} admitted_stage={} refused_ordinal={ordinal} reason=Capacity",
                    checkpoint.source.responses.len(),
                    ordinal - 1
                );
                return checkpoint;
            }
            assert_eq!(next.record.generation, checkpoint.record.generation + 1);
            assert_eq!(
                next.source.responses.last().unwrap().status,
                NativeResponseStatus::Accepted
            );
            checkpoint = next;
        }
        panic!("R21f: completed lineage must reach the terminal-copy boundary");
    })
    .await;
    assert!(before.ledger.lifecycle.waiting_clients.is_empty());
    assert!(
        before
            .ledger
            .lifecycle
            .exchanges
            .values()
            .all(|state| state == "Terminal")
    );
    assert!(
        before
            .ledger
            .groups
            .iter()
            .all(|group| group.state == "Completed")
    );
    eprintln!(
        "R21f growth elapsed_ms={} generations={} active={} copy={}",
        started.elapsed().as_millis(),
        before.record.generation,
        before.record.capacity["active_bytes"],
        before.record.active.byte_len
    );
    r21_guard_growth(started, async {
        let disk_before =
            std::fs::read(session.directory.path().join("native_history/current.json")).unwrap();
        session
            .native_ended
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let start = session.observed.lock().unwrap().len();
        server.enqueue_response("/v1/messages", native_history_script(frames));
        session.sample().await;
        let events = session.observed.lock().unwrap()[start..].to_vec();
        assert_eq!(
            r18_terminal_observation(&events),
            vec![json!({"completed":ordinary})],
            "R21f: native capacity does not change the ordinary mixed handoff"
        );
        let attempts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                    lease,
                    evidence: NativeEvidenceEvent::Attempt(attempt),
                    ..
                } => Some((lease, attempt)),
                _ => None,
            })
            .collect();
        if !attempts.is_empty() {
            r21a_native_ack(&session).await;
        }
        let read = session.actor.chat_state_handle.read_native_history().await;
        assert!(
            read.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
            "R21f: mixed handoff must not append Capacity inside an issued lease; error={:?}",
            read.as_ref().err()
        );
        let checkpoint = read.unwrap().checkpoint.unwrap();
        if attempts.is_empty() {
            assert_eq!(
                checkpoint.bytes, before.bytes,
                "R21f: admission refusal retains every acknowledged generation"
            );
            assert_eq!(
                std::fs::read(session.directory.path().join("native_history/current.json"))
                    .unwrap(),
                disk_before
            );
            assert!(
                matches!(
                    session
                        .actor
                        .chat_state_handle
                        .begin_native_capture(
                            checkpoint.record.lineage.id.clone(),
                            "r21f-refused".into(),
                            before.record.generation + 1
                        )
                        .await,
                    Err(NativeUnavailable::Capacity)
                ),
                "R21f: refusal occurs at admission"
            );
        } else {
            assert_eq!(attempts.len(), 1);
            let (lease, attempt) = attempts[0];
            assert_eq!(
                attempt.status,
                NativeResponseStatus::Accepted,
                "R21f: an admitted mixed handoff is retained completely"
            );
            assert!(attempt.stream_complete);
            assert_eq!(attempt.blocks.len(), 6);
            assert_eq!(checkpoint.record.generation, before.record.generation + 1);
            assert_eq!(
                checkpoint.ledger.lifecycle.exchanges[lease.request()],
                "LiveBound"
            );
            assert!(
                checkpoint
                    .ledger
                    .lifecycle
                    .waiting_clients
                    .iter()
                    .any(|waiting| waiting.client_id == "toolu_r21f"
                        && waiting.delivery == "Waiting")
            );
            assert!(checkpoint.record.capacity["terminal_active_bytes"] > 0);
            assert!(checkpoint.record.capacity["terminal_ledger_bytes"] > 0);
        }
        assert!(
            checkpoint
                .source
                .responses
                .starts_with(&before.source.responses)
        );
        assert!(checkpoint.ledger.usage.starts_with(&before.ledger.usage));
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        );
        let disk = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(disk.bytes, checkpoint.bytes);
        let record: Value = serde_json::from_slice(
            &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
        )
        .unwrap();
        let source = native_blob(session.directory.path(), &record["source"]);
        let ledger = native_blob(session.directory.path(), &record["ledger"]);
        assert_eq!(
            source["responses"].as_array().unwrap().len(),
            before.source.responses.len() + attempts.len()
        );
        assert_eq!(
            ledger["usage"].as_array().unwrap().len(),
            before.ledger.usage.len() + attempts.len()
        );
        if let Some((lease, attempt)) = attempts.first() {
            assert_eq!(
                source["responses"].as_array().unwrap().last().unwrap()["status"],
                "Accepted"
            );
            assert_eq!(
                ledger["lifecycle"]["exchanges"][lease.request()],
                "LiveBound"
            );
            assert_eq!(
                ledger["lifecycle"]["waiting_clients"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["client_id"],
                "toolu_r21f"
            );
            assert_eq!(
                ledger["lifecycle"]["waiting_clients"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["delivery"],
                "Waiting"
            );
            assert_eq!(
                ledger["usage"].as_array().unwrap().last().unwrap()["observed"],
                serde_json::to_value(&attempt.usage).unwrap()
            );
        }
        let full = adapter
            .load_session(&session.actor.session_info)
            .await
            .unwrap();
        let light = adapter
            .load_session_without_updates(&session.actor.session_info)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        disk.matches_history(&full.chat_history).unwrap();
        eprintln!(
            "R21f boundary binding=active retained={} admitted={} alone_ms={}",
            before.record.generation,
            attempts.len(),
            started.elapsed().as_millis()
        );
    })
    .await;
}

#[test]
fn native_history_mixed_handoff_funds_terminal_copies() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, r21f_mixed_boundary());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_diverged_request_rejects_append_ack() {
    tokio::task::LocalSet::new().run_until(async {
        use crate::session::storage::StorageAdapter;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        use xai_grok_test_support::{InferenceEndpoint, InferenceRequestMatcher};
        let ordinary = r17_unleased_output(native_history_frames(), None).await;
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
        let session = NativeHistorySession::new(&server).await;
        session.sample().await;
        r21a_native_ack(&session).await;
        let before = session.actor.chat_state_handle.read_native_history().await.unwrap().checkpoint.unwrap();
        let directory = session.directory.path().join("native_history");
        let authority = std::fs::read(directory.join("authority.json")).unwrap();
        let current = std::fs::read(directory.join("current.json")).unwrap();
        session.actor.chat_state_handle.push_user_message_and_ack(ConversationItem::user("second request")).await;
        let (mut request, binding) = session.actor.chat_state_handle.build_request_with_binding(
            u8_with_entry(xai_chat_state::NativeToolCandidates::builtins_only(Vec::new())), None, false, None,
            session.actor.session_id_string(), "r21f-divergence".into()).await.unwrap();
        request.x_grok_turn_idx = Some(session.actor.current_turn_number.get().to_string());
        let request_id = xai_grok_sampler::RequestId::random();
        let lease = session.actor.chat_state_handle.begin_native_capture(
            before.record.lineage.id.clone(), request_id.as_str().into(), 2).await.unwrap();
        let config = session.actor.turn_sampler_config_from_binding(&binding).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sampler = xai_grok_sampler::SamplerActor::spawn(config.clone(),
            xai_grok_sampler::RetryPolicy { max_retries: 0, ..Default::default() }, tx);
        let mut blocked = server.expect_response_blocked("r21f-divergence",
            InferenceRequestMatcher::foreground(InferenceEndpoint::Messages),
            native_history_script(native_history_frames()));
        let submitted_lease = lease.clone();
        let submitted_id = request_id.clone();
        let running = tokio::task::spawn_local(async move {
            sampler.submit_and_collect_with_native_capture(submitted_id, request, config, submitted_lease).await
        });
        tokio::time::timeout(NATIVE_TIMEOUT, blocked.wait_blocked()).await.unwrap();
        session.actor.chat_state_handle.replace_conversation(vec![ConversationItem::user("changed while request is in flight")]);
        let changed = session.actor.chat_state_handle.get_conversation().await;
        assert_eq!(before.matches_history(&changed), Err(NativeUnavailable::StaleHistory));
        blocked.release();
        let result = tokio::time::timeout(NATIVE_TIMEOUT, running).await.unwrap().unwrap();
        let (response, _) = result.result.unwrap();
        assert_eq!(native_response_observation(&response), ordinary,
            "R21f M1: stale native history does not replace the ordinary response");
        let mut attempts = 0;
        let mut ended = false;
        while !ended {
            let event = tokio::time::timeout(NATIVE_TIMEOUT, rx.recv()).await.unwrap().unwrap();
            if let xai_grok_sampler::SamplingEvent::NativeAttemptEvidence { request_id: id, lease: delivered, evidence } = event {
                assert_eq!(id, request_id);
                assert!(delivered.same_lease(&lease));
                match evidence {
                    NativeEvidenceEvent::Attempt(attempt) => {
                        attempts += 1;
                        assert!(attempt.admitted && attempt.stream_complete);
                        let ack = session.actor.chat_state_handle.append_native_evidence(
                            id.as_str().into(), delivered, NativeEvidenceEvent::Attempt(attempt)).await;
                        assert_eq!(ack, Err(NativeUnavailable::StaleHistory),
                            "R21f M1: append failure must not acknowledge a discarded generation");
                    }
                    NativeEvidenceEvent::End => {
                        session.actor.chat_state_handle.append_native_evidence(id.as_str().into(), delivered, NativeEvidenceEvent::End).await.unwrap();
                        ended = true;
                    }
                }
            }
        }
        assert_eq!(attempts, 1);
        assert_eq!(server.messages_request_count(), 2);
        r14_flush_native_session(&session).await;
        assert_eq!(std::fs::read(directory.join("authority.json")).unwrap(), authority);
        assert_eq!(std::fs::read(directory.join("current.json")).unwrap(), current);
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
        assert!(matches!(adapter.read_native_history(&session.actor.session_info).await, Err(NativeUnavailable::StaleHistory)));
        assert!(matches!(session.actor.chat_state_handle.read_native_history().await, Err(NativeUnavailable::StaleHistory)));
    }).await;
}

fn r21l_source_frames(ordinal: u64, padding: usize) -> Vec<Value> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut frames = r21a_partial_frames(1, 0);
    let terminal = frames.len() - 2;
    let mut text = Vec::new();
    for index in 2..4 {
        let block =
            json!({"type":"text","text":format!("{ordinal:04}:{index}:{}", "x".repeat(padding))});
        assert!(native_encoded_len(&block, NATIVE_BLOCK_BYTES).is_ok());
        text.push(json!({"type":"content_block_start","index":index,"content_block":block}));
        text.push(json!({"type":"content_block_stop","index":index}));
    }
    frames.splice(terminal..terminal, text);
    frames
}

fn r21l_source_headroom(
    checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
) -> [(&'static str, u64); 4] {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    [
        (
            "source",
            NATIVE_SOURCE_BYTES
                .saturating_sub(checkpoint.record.capacity["source_bytes"])
                .saturating_sub(checkpoint.record.source.byte_len),
        ),
        (
            "active",
            NATIVE_ACTIVE_BYTES
                .saturating_sub(checkpoint.record.capacity["active_bytes"])
                .saturating_sub(checkpoint.record.active.byte_len * 2),
        ),
        (
            "ledger",
            NATIVE_LEDGER_BYTES
                .saturating_sub(checkpoint.record.capacity["ledger_bytes"])
                .saturating_sub(checkpoint.record.ledger.byte_len * 2),
        ),
        (
            "control",
            NATIVE_CONTROL_BYTES.saturating_sub(checkpoint.record.capacity["control_bytes"]),
        ),
    ]
}

async fn r21l_grow_source(
    session: &NativeHistorySession,
    server: &MockInferenceServer,
) -> Arc<xai_chat_state::persistence::native::NativeCheckpoint> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut previous: Option<Arc<xai_chat_state::persistence::native::NativeCheckpoint>> = None;
    for ordinal in 1..=NATIVE_SOURCE_RESPONSES {
        let available = previous.as_ref().map_or(NATIVE_ACTIVE_BYTES, |checkpoint| {
            r21l_source_headroom(checkpoint)
                .into_iter()
                .map(|(_, bytes)| bytes)
                .min()
                .unwrap()
        });
        let padding = (NATIVE_BLOCK_BYTES - NATIVE_BLOCK_BYTES / 32)
            .min(available.saturating_sub(NATIVE_RESPONSE_BYTES / 16) / 8)
            as usize;
        assert!(padding > 0, "R21l: source growth retains a legal payload");
        session
            .native_ended
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let start = session.observed.lock().unwrap().len();
        server.enqueue_response(
            "/v1/messages",
            native_history_script(r21l_source_frames(ordinal, padding)),
        );
        assert!(session.sample_outcome().await.is_err());
        r21a_native_ack(session).await;
        let attempts = session.observed.lock().unwrap()[start..]
            .iter()
            .filter_map(|event| match event {
                xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                    evidence: NativeEvidenceEvent::Attempt(attempt),
                    ..
                } => Some(attempt.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].blocks.len(), 4);
        assert!(
            matches!(attempts[0].status, NativeResponseStatus::PartialTerminal(reason) if reason != NativeUnavailable::Capacity)
        );
        assert!(
            attempts[0]
                .blocks
                .iter()
                .all(|block| block.state == NativeBlockState::ClosedFaithful)
        );
        let read = session.actor.chat_state_handle.read_native_history().await;
        assert!(
            read.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
            "R21l: source-copy funding must retain every admitted generation; growth={ordinal}, error={:?}",
            read.as_ref().err()
        );
        let checkpoint = read.unwrap().checkpoint.unwrap();
        assert_eq!(checkpoint.record.generation, ordinal);
        assert_eq!(checkpoint.source.responses.len() as u64, ordinal);
        assert_eq!(checkpoint.source.ordered_blocks.len() as u64, ordinal * 4);
        assert_eq!(checkpoint.ledger.usage.len() as u64, ordinal);
        assert!(checkpoint.active.view_links.is_empty());
        assert_eq!(server.messages_request_count() as u64, ordinal);
        let remaining = NATIVE_SOURCE_BYTES - checkpoint.record.capacity["source_bytes"];
        eprintln!(
            "R21l growth generation={ordinal} source={} copy={} remaining={remaining} padding={padding}",
            checkpoint.record.capacity["source_bytes"], checkpoint.record.source.byte_len
        );
        if remaining <= checkpoint.record.source.byte_len * 4 {
            return checkpoint;
        }
        previous = Some(checkpoint);
    }
    panic!("R21l: legal partial responses must reach the source-copy boundary");
}

async fn r21l_source_boundary(boundary: NativeRetryBoundary) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut frames = r21a_partial_frames(1, 0);
    let terminal = frames.len() - 2;
    frames[terminal]["delta"]["stop_reason"] = json!("end_turn");
    frames[terminal + 1] = json!({"type":"message_stop"});
    frames.splice(terminal..terminal, [
        json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":"done"}}),
        json!({"type":"content_block_stop","index":2}),
    ]);
    let ordinary = r17_unleased_output(frames.clone(), None).await;
    let server = MockInferenceServer::start().await.unwrap();
    let session = NativeHistorySession::new(&server).await;
    let started = std::time::Instant::now();
    r21_guard_growth(started, async {
        let mut before = r21l_grow_source(&session, &server).await;
        let binding = r21l_source_headroom(&before).into_iter().min_by_key(|(_, bytes)| *bytes).unwrap();
        assert_eq!(binding.0, "source", "R21l: the observer must bind the source partition");
        eprintln!("R21l growth witness=source boundary={boundary:?} elapsed_ms={} generations={} source={} copy={}",
            started.elapsed().as_millis(), before.record.generation,
            before.record.capacity["source_bytes"], before.record.source.byte_len);
        let mut admitted = 0;
        let mut refused = false;
        for _ in 0..NATIVE_SOURCE_RESPONSES {
            let current_path = session.directory.path().join("native_history/current.json");
            let authority_path = session.directory.path().join("native_history/authority.json");
            let current_before = std::fs::read(&current_path).unwrap();
            let authority_before = std::fs::read(&authority_path).unwrap();
            session.native_ended.store(false, std::sync::atomic::Ordering::SeqCst);
            let start = session.observed.lock().unwrap().len();
            server.enqueue_response("/v1/messages", native_history_script(frames.clone()));
            session.sample().await;
            let events = session.observed.lock().unwrap()[start..].to_vec();
            assert_eq!(r18_terminal_observation(&events), vec![json!({"completed":ordinary})],
                "R21l: source capacity leaves the ordinary result unchanged");
            let attempts = events.iter().filter_map(|event| match event {
                xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                    evidence: NativeEvidenceEvent::Attempt(attempt), ..
                } => Some(attempt),
                _ => None,
            }).collect::<Vec<_>>();
            if !attempts.is_empty() {
                r21a_native_ack(&session).await;
            }
            let read = session.actor.chat_state_handle.read_native_history().await;
            assert!(read.as_ref().is_ok_and(|read| read.checkpoint.is_some()),
                "R21l: source-copy funding must retain every admitted generation; boundary={boundary:?}, error={:?}", read.as_ref().err());
            let checkpoint = read.unwrap().checkpoint.unwrap();
            if attempts.is_empty() {
                assert!(matches!(boundary, NativeRetryBoundary::Refusal));
                assert_eq!(checkpoint.bytes, before.bytes, "R21l: source refusal preserves the acknowledged checkpoint");
                assert_eq!(std::fs::read(&current_path).unwrap(), current_before);
                assert_eq!(std::fs::read(&authority_path).unwrap(), authority_before);
                assert!(matches!(session.actor.chat_state_handle.begin_native_capture(
                    checkpoint.record.lineage.id.clone(), "r21l-refused".into(), checkpoint.record.generation + 1).await,
                    Err(NativeUnavailable::Capacity)), "R21l: source exhaustion is refused at admission");
                assert_eq!(r21l_source_headroom(&checkpoint).into_iter().min_by_key(|(_, bytes)| *bytes).unwrap().0, "source");
                refused = true;
            } else {
                assert_eq!(attempts.len(), 1);
                assert_eq!(checkpoint.record.generation, before.record.generation + 1);
                assert_eq!(checkpoint.source.responses.len(), before.source.responses.len() + 1);
                assert_eq!(checkpoint.ledger.usage.len(), before.ledger.usage.len() + 1);
                assert!(checkpoint.source.responses.starts_with(&before.source.responses));
                assert!(checkpoint.ledger.usage.starts_with(&before.ledger.usage));
                if matches!(boundary, NativeRetryBoundary::Fit) {
                    assert_eq!(attempts[0].status, NativeResponseStatus::Accepted, "R21l: source-bound FIT retained in full");
                    assert!(attempts[0].stream_complete);
                    assert_eq!(attempts[0].blocks.len(), 3);
                }
                admitted += 1;
            }
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
            let disk = adapter.read_native_history(&session.actor.session_info).await.unwrap().checkpoint.unwrap();
            assert_eq!(disk.bytes, checkpoint.bytes);
            let record: Value = serde_json::from_slice(&std::fs::read(&current_path).unwrap()).unwrap();
            let source = native_blob(session.directory.path(), &record["source"]);
            let ledger = native_blob(session.directory.path(), &record["ledger"]);
            assert_eq!(source["responses"].as_array().unwrap().len(), checkpoint.source.responses.len());
            assert_eq!(ledger["usage"].as_array().unwrap().len(), checkpoint.ledger.usage.len());
            if let Some(attempt) = attempts.first() {
                assert_eq!(ledger["usage"].as_array().unwrap().last().unwrap()["observed"], serde_json::to_value(&attempt.usage).unwrap());
                assert_eq!(ledger["usage"].as_array().unwrap().last().unwrap()["http_dispatches"], 1);
                if matches!(boundary, NativeRetryBoundary::Fit) {
                    assert_eq!(source["responses"].as_array().unwrap().last().unwrap()["status"], "Accepted");
                    for (stored, captured) in source["ordered_blocks"].as_array().unwrap().iter().rev().take(3).zip(attempt.blocks.iter().rev()) {
                        assert_eq!(native_blob(session.directory.path(), &stored["block"]), serde_json::from_str::<Value>(&captured.raw).unwrap());
                    }
                }
            }
            let full = adapter.load_session(&session.actor.session_info).await.unwrap();
            let light = adapter.load_session_without_updates(&session.actor.session_info).await.unwrap();
            assert_eq!(serde_json::to_value(&full.chat_history).unwrap(), serde_json::to_value(&light.chat_history).unwrap());
            disk.matches_history(&full.chat_history).unwrap();
            eprintln!("R21l boundary={boundary:?} generation={} source={} copy={} envelopes={} elapsed_ms={}",
                checkpoint.record.generation, checkpoint.record.capacity["source_bytes"], checkpoint.record.source.byte_len,
                attempts.len(), started.elapsed().as_millis());
            if refused || matches!(boundary, NativeRetryBoundary::Fit) {
                break;
            }
            before = checkpoint;
        }
        assert!(admitted > 0, "R21l: the source boundary includes a retained FIT capture");
        assert_eq!(refused, matches!(boundary, NativeRetryBoundary::Refusal));
    }).await;
}

#[test]
fn native_history_source_generation_fits_and_reloads() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new()
                .block_on(&runtime, r21l_source_boundary(NativeRetryBoundary::Fit));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn native_history_source_generation_refusal_preserves_checkpoint() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new()
                .block_on(&runtime, r21l_source_boundary(NativeRetryBoundary::Refusal));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[derive(Debug, Clone)]
struct U5aClientTool {
    name: &'static str,
    kind: xai_grok_tools::types::tool::ToolKind,
    executions: Arc<std::sync::atomic::AtomicUsize>,
}

impl xai_grok_tools::types::tool_metadata::ToolMetadata for U5aClientTool {
    fn kind(&self) -> xai_grok_tools::types::tool::ToolKind {
        self.kind
    }
    fn tool_namespace(&self) -> xai_grok_tools::types::tool::ToolNamespace {
        xai_grok_tools::types::tool::ToolNamespace::MCP
    }
    fn description_template(&self) -> &str {
        "Offline primary-resolution tool"
    }
}

impl xai_tool_runtime::Tool for U5aClientTool {
    type Args = Value;
    type Output = xai_grok_tools::types::output::ToolOutput;
    fn id(&self) -> xai_tool_protocol::ToolId {
        xai_tool_protocol::ToolId::new(self.name).unwrap()
    }
    fn description(
        &self,
        _: &xai_tool_runtime::ListToolsContext,
    ) -> xai_tool_types::ToolDescription {
        xai_tool_types::ToolDescription::new(self.name, "Offline primary-resolution tool")
    }
    async fn run(
        &self,
        _: xai_tool_runtime::ToolCallContext,
        _: Value,
    ) -> Result<Self::Output, xai_tool_runtime::ToolError> {
        self.executions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(xai_grok_tools::types::output::ToolOutput::Text(
            "offline client result".into(),
        ))
    }
}

struct U5aPrimarySession {
    actor: Arc<SessionActor>,
    persistence: crate::session::persistence::PersistenceHandle,
    directory: tempfile::TempDir,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _models: tempfile::TempDir,
    executions: Arc<std::sync::atomic::AtomicUsize>,
    source_acks: tokio::sync::mpsc::UnboundedReceiver<()>,
    release_decision: Arc<tokio::sync::Semaphore>,
    resolution_writes:
        tokio::sync::mpsc::UnboundedReceiver<xai_chat_state::persistence::native::NativeWrite>,
    resolution_gate: Arc<tokio::sync::Semaphore>,
    gate_enabled: Arc<std::sync::atomic::AtomicBool>,
    resolution_ack_count: Arc<std::sync::atomic::AtomicUsize>,
    lose_resolution_reply: Arc<std::sync::atomic::AtomicBool>,
    capture_projection: Arc<std::sync::atomic::AtomicBool>,
    projection_writes: tokio::sync::mpsc::UnboundedReceiver<
        xai_chat_state::persistence::native::NativeProjectionWrite,
    >,
    capture_checkpoint: Arc<std::sync::atomic::AtomicBool>,
    checkpoint_writes:
        tokio::sync::mpsc::UnboundedReceiver<xai_chat_state::persistence::native::NativeWrite>,
    chat_proxy: tokio::sync::mpsc::UnboundedSender<PersistenceMsg>,
    projection_attempts:
        Arc<std::sync::Mutex<Vec<xai_chat_state::persistence::native::NativeProjectionWrite>>>,
    projection_acks: tokio::sync::mpsc::UnboundedReceiver<
        xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
    >,
    lose_projection_reply: Arc<std::sync::atomic::AtomicBool>,
    native_notifications: Arc<std::sync::Mutex<Vec<Value>>>,
    /// Swallow whole-history rewrites before they reach disk (a rewrite whose write was lost).
    drop_chat_replace: Arc<std::sync::atomic::AtomicBool>,
    /// Hold the next native reconcile read past the actor's 5 s wait (a slow disk, once).
    stall_next_reconcile_read: Arc<std::sync::atomic::AtomicBool>,
    /// Fail every prefix rewrite (compaction, prune, repair) before it reaches disk.
    fail_native_rewrites: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for U5aPrimarySession {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl U5aPrimarySession {
    async fn new(server: &MockInferenceServer) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let config = xai_grok_sampler::SamplerConfig {
            base_url: server.url(),
            model: "u5a".into(),
            api_key: Some("u5a-loopback".into()),
            api_backend: xai_grok_sampler::ApiBackend::Messages,
            max_completion_tokens: Some(4096),
            max_retries: Some(0),
            ..Default::default()
        };
        let info = crate::session::info::Info {
            id: acp::SessionId::new(format!(
                "u5a-{}",
                directory.path().file_name().unwrap().to_string_lossy()
            )),
            cwd: directory.path().to_string_lossy().into_owned(),
        };
        let persistence = crate::session::persistence::new_with_explicit_dir(
            &info,
            directory.path().to_path_buf(),
            acp::ModelId::new("u5a"),
            xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
            "u5a".into(),
            crate::session::persistence::ExplicitSessionOpen::New {
                identity: None,
                next_trace_turn: None,
            },
        )
        .await
        .unwrap();
        let (chat_tx, mut chat_rx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
        let (resolution_tx, resolution_writes) = tokio::sync::mpsc::unbounded_channel();
        let resolution_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = resolution_gate.clone();
        let gate_enabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let enabled = gate_enabled.clone();
        let lose_resolution_reply = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lose_reply = lose_resolution_reply.clone();
        let (projection_tx, projection_writes) = tokio::sync::mpsc::unbounded_channel();
        let capture_projection = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let capture = capture_projection.clone();
        let projection_attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let attempts = projection_attempts.clone();
        let (projection_ack_tx, projection_acks) = tokio::sync::mpsc::unbounded_channel();
        let lose_projection_reply = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lose_projection = lose_projection_reply.clone();
        let (checkpoint_tx, checkpoint_writes) = tokio::sync::mpsc::unbounded_channel();
        let capture_checkpoint = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let capture_source = capture_checkpoint.clone();
        let drop_chat_replace = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_replace = drop_chat_replace.clone();
        let stall_next_reconcile_read = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stall_read = stall_next_reconcile_read.clone();
        let fail_native_rewrites = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_rewrites = fail_native_rewrites.clone();
        let real = persistence.tx.clone();
        let resolution_ack_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ack_count = resolution_ack_count.clone();
        let disk = tokio::task::spawn_local(async move {
            while let Some(message) = chat_rx.recv().await {
                match message {
                    PersistenceMsg::PersistNativeCheckpointAndAck {
                        write,
                        pending: _,
                        respond_to,
                    } if capture_source.load(std::sync::atomic::Ordering::SeqCst) => {
                        checkpoint_tx.send(write).unwrap();
                        let _ = respond_to.send(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence));
                    }
                    PersistenceMsg::PersistNativeProjectionAndAck { write, respond_to }
                        if capture.load(std::sync::atomic::Ordering::SeqCst) =>
                    {
                        projection_tx.send(write).unwrap();
                        let _ = respond_to.send(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence));
                    }
                    PersistenceMsg::PersistNativeProjectionAndAck { write, respond_to } => {
                        attempts.lock().unwrap().push(write.clone());
                        let (disk_tx, disk_rx) = tokio::sync::oneshot::channel();
                        real.send(PersistenceMsg::PersistNativeProjectionAndAck {
                            write,
                            respond_to: disk_tx,
                        })
                        .unwrap();
                        let result = disk_rx.await.unwrap();
                        if let Ok(ack) = &result {
                            projection_ack_tx.send(ack.clone()).unwrap();
                        }
                        if lose_projection.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            drop(respond_to);
                        } else {
                            let _ = respond_to.send(result);
                        }
                    }
                    PersistenceMsg::PersistNativeGenerationAndAck { write, respond_to }
                        if write.transaction.starts_with("primary:")
                            && enabled.load(std::sync::atomic::Ordering::SeqCst) =>
                    {
                        resolution_tx.send(write.clone()).unwrap();
                        gate.acquire().await.unwrap().forget();
                        let (disk_tx, disk_rx) = tokio::sync::oneshot::channel();
                        real.send(PersistenceMsg::PersistNativeGenerationAndAck {
                            write,
                            respond_to: disk_tx,
                        })
                        .unwrap();
                        let result = disk_rx.await.unwrap();
                        if result.is_ok() {
                            ack_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        if lose_reply.load(std::sync::atomic::Ordering::SeqCst) {
                            drop(respond_to);
                        } else {
                            let _ = respond_to.send(result);
                        }
                    }
                    PersistenceMsg::ReplaceChatHistory(_)
                        if drop_replace.load(std::sync::atomic::Ordering::SeqCst) => {}
                    PersistenceMsg::PersistNativeRewriteAndAck { respond_to, .. }
                        if fail_rewrites.load(std::sync::atomic::Ordering::SeqCst) =>
                    {
                        let _ = respond_to.send(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence));
                    }
                    message @ PersistenceMsg::ReadNativeReconcile { .. }
                        if stall_read.swap(false, std::sync::atomic::Ordering::SeqCst) =>
                    {
                        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                        real.send(message).unwrap();
                    }
                    message => {
                        real.send(message).unwrap();
                    }
                }
            }
        });
        let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        let native_notifications = Arc::new(std::sync::Mutex::new(Vec::new()));
        let notifications = native_notifications.clone();
        let gateway = tokio::task::spawn_local(async move {
            while let Some(message) = gateway_rx.recv().await {
                if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                    let value = serde_json::to_value(&args.request).unwrap();
                    if value["_meta"]["nativeHistoryAccounting"].is_object() {
                        notifications.lock().unwrap().push(value);
                    }
                    let _ = args.response_tx.send(Ok(()));
                }
            }
        });
        let (mut actor, _) = create_test_actor_with_chat_persistence(
            0,
            256_000,
            85,
            gateway_tx,
            persistence.tx.clone(),
            Box::new(
                crate::session::chat_persistence::ChannelChatPersistence::new(chat_tx.clone()),
            ),
        )
        .await;
        actor.session_info = info;
        actor.attach_non_interactive.set(true);
        actor.max_retries = 0;
        actor.compaction.compaction_mode = xai_chat_state::CompactionMode::Summary;
        {
            let mut slot = actor.agent.borrow_mut();
            let mut policy = slot.compaction_policy().clone();
            policy.two_pass_enabled = false;
            policy.remote_compaction_v2 = false;
            policy.memory_flush_enabled = false;
            *slot = xai_grok_agent::Agent::new(
                slot.definition().clone(),
                slot.prompt_context().clone(),
                slot.system_prompt().to_string(),
                slot.tool_bridge().clone(),
                slot.reminder_policy().clone(),
                policy,
                Vec::new(),
                true,
            );
        }
        actor.memory.flush_config.enabled = false;
        actor.memory.dream_config.enabled = false;
        actor.memory.save_on_end = false;
        let (manager, models) = manager_with_entries();
        let mut entry = entry_with_search_flag("u5a", true);
        entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
        entry.api_base_url = Some(server.url());
        entry.api_key = Some("u5a-loopback".into());
        manager.insert_test_entry("u5a", entry);
        manager.set_current_model_id(acp::ModelId::new("u5a"));
        actor.models_manager = manager;
        let mut binding = actor
            .chat_state_handle
            .capture_transport_binding()
            .await
            .unwrap();
        binding.config.base_url = server.url();
        binding.config.model = "u5a".into();
        binding.config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
        binding.config.supports_search_tool = true;
        binding.config.max_completion_tokens = Some(4096);
        binding.config.max_retries = Some(0);
        binding.credentials.api_key = Some("u5a-loopback".into());
        binding.credentials.auth_type = xai_chat_state::AuthType::ApiKey;
        actor
            .chat_state_handle
            .install_transport_binding(binding)
            .await
            .unwrap();
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for name in ["alpha__lookup", "zeta__fetch"] {
            actor
                .agent
                .borrow()
                .tool_bridge()
                .register_mcp_tools(
                    name.into(),
                    U5aClientTool {
                        name,
                        kind: xai_grok_tools::types::tool::ToolKind::Other,
                        executions: executions.clone(),
                    },
                    Some(json!({"type":"object","properties":{},"additionalProperties":false})),
                )
                .unwrap();
        }
        let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
        actor.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
            config,
            xai_grok_sampler::RetryPolicy {
                max_retries: 0,
                ..Default::default()
            },
            sampler_tx,
        );
        let actor = Arc::new(actor);
        let drainer = actor.clone();
        let (source_tx, source_acks) = tokio::sync::mpsc::unbounded_channel();
        let release_decision = Arc::new(tokio::sync::Semaphore::new(0));
        let resume = release_decision.clone();
        let sampler = tokio::task::spawn_local(async move {
            while let Some(event) = sampler_rx.recv().await {
                let accepted = matches!(&event, xai_grok_sampler::SamplingEvent::NativeAttemptEvidence { evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::Attempt(attempt), .. } if attempt.status == xai_grok_sampling_types::conversation::native_search_history::NativeResponseStatus::Accepted);
                drainer.handle_sampling_event(event).await;
                if accepted {
                    source_tx.send(()).unwrap();
                    resume.acquire().await.unwrap().forget();
                }
            }
        });
        Self {
            actor,
            persistence,
            directory,
            tasks: vec![gateway, sampler, disk],
            _models: models,
            executions,
            source_acks,
            release_decision,
            resolution_writes,
            resolution_gate,
            gate_enabled,
            resolution_ack_count,
            lose_resolution_reply,
            capture_projection,
            projection_writes,
            chat_proxy: chat_tx,
            capture_checkpoint,
            checkpoint_writes,
            projection_attempts,
            projection_acks,
            lose_projection_reply,
            native_notifications,
            drop_chat_replace,
            stall_next_reconcile_read,
            fail_native_rewrites,
        }
    }
}

fn u5a_frames(stop: &str, tools: usize) -> Vec<Value> {
    let mut frames = vec![
        json!({"type":"message_start","message":{"id":"msg_u5a","type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srvtoolu_u5a","name":"tool_search_tool_regex","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"lookup\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_search_tool_result","tool_use_id":"srvtoolu_u5a","content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"alpha__lookup"},{"type":"tool_reference","tool_name":"zeta__fetch"}]}}}),
        json!({"type":"content_block_stop","index":1}),
    ];
    for index in 0..tools {
        frames.push(json!({"type":"content_block_start","index":index+2,"content_block":{"type":"tool_use","id":format!("toolu_u5a_{index}"),"name":"alpha__lookup","input":{}}}));
        frames.push(json!({"type":"content_block_delta","index":index+2,"delta":{"type":"input_json_delta","partial_json":"{}"}}));
        frames.push(json!({"type":"content_block_stop","index":index+2}));
    }
    frames.extend([
        json!({"type":"content_block_start","index":tools+2,"content_block":{"type":"text","text":"native primary response"}}),
        json!({"type":"content_block_stop","index":tools+2}),
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"input_tokens":11,"output_tokens":7}}),
        json!({"type":"message_stop"}),
    ]);
    frames
}

fn u5a_disk_parts(session: &U5aPrimarySession) -> (Value, Value, Value, Value) {
    let record: Value = serde_json::from_slice(
        &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
    )
    .unwrap();
    let source = native_blob(session.directory.path(), &record["source"]);
    let active = native_blob(session.directory.path(), &record["active"]);
    let ledger = native_blob(session.directory.path(), &record["ledger"]);
    (record, source, active, ledger)
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_native_primary_has_no_active_links_and_next_capture_survives() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for stop in ["refusal", "model_context_window_exceeded"] {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response("/v1/messages", native_history_script(u5a_frames(stop, 1)));
                let mut session = U5aPrimarySession::new(&server).await;
                session
                    .actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::user(
                        "find and use the exact tool",
                    ))
                    .await;
                let actor = session.actor.clone();
                let running = tokio::task::spawn_local(async move {
                    actor
                        .process_conversation_turn_with_recovery(
                            "u5a-reject",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(None),
                            &mut Default::default(),
                        )
                        .await
                });
                tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    !running.is_finished(),
                    "primary decision remains held after real source ACK"
                );
                let (_, source, active, ledger) = u5a_disk_parts(&session);
                assert_eq!(source["schema_version"], 3);
                assert!(
                    active["view_links"].as_array().unwrap().is_empty(),
                    "U5a source ACK must not publish active links before the primary decision"
                );
                assert!(
                    ledger["accounting"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|entry| entry["view_item"].is_null()
                            && entry["view_digest"].is_null()
                            && entry["role"] == "SourceOnly")
                );
                session.release_decision.add_permits(1);
                let outcome = tokio::time::timeout(NATIVE_TIMEOUT, running)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert!(matches!(outcome, TurnOutcome::Completed { .. }));
                assert_eq!(
                    session.executions.load(std::sync::atomic::Ordering::SeqCst),
                    0
                );
                let (_, retained, active, ledger) = u5a_disk_parts(&session);
                assert_eq!(
                    retained, source,
                    "primary rejection preserves exact source and A1 identities"
                );
                assert!(active["view_links"].as_array().unwrap().is_empty());
                assert!(
                    ledger["lifecycle"]["waiting_clients"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|client| client["delivery"] == "Unavailable"),
                    "U5a rejected client obligations must be unavailable"
                );
                assert!(
                    ledger["transitions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry["primary_resolution"] == "Rejected"),
                    "U5a owns a durable rejected resolution"
                );
                u5a_independent_reader_control(&session).await;
                if stop == "refusal" {
                    server.enqueue_response(
                        "/v1/messages",
                        native_history_script(u5a_frames("end_turn", 0)),
                    );
                    session.release_decision.add_permits(1);
                    session
                        .actor
                        .chat_state_handle
                        .push_user_message_and_ack(ConversationItem::user(
                            "capture the next ordinary turn",
                        ))
                        .await;
                    session
                        .actor
                        .process_conversation_turn_with_recovery(
                            "u5a-next",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(None),
                            &mut Default::default(),
                        )
                        .await
                        .unwrap();
                    use crate::session::storage::StorageAdapter;
                    let adapter =
                        crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                            session.directory.path().to_path_buf(),
                        );
                    let read = adapter
                        .read_native_history(&session.actor.session_info)
                        .await
                        .unwrap()
                        .checkpoint
                        .unwrap();
                    assert_eq!(
                        read.source.responses.len(),
                        2,
                        "U5a next genuine primary capture is acknowledged"
                    );
                    let full = adapter
                        .load_session(&session.actor.session_info)
                        .await
                        .unwrap();
                    let light = adapter
                        .load_session_without_updates(&session.actor.session_info)
                        .await
                        .unwrap();
                    assert_eq!(
                        serde_json::to_value(&full.chat_history).unwrap(),
                        serde_json::to_value(&light.chat_history).unwrap()
                    );
                    read.matches_history(&full.chat_history).unwrap();
                    assert!(
                        !read.active.view_links.is_empty(),
                        "accepted primary must publish its exact mappings"
                    );
                }
            }
            u5a_disk_controls().await;
            u5a_resolution_failure_controls().await;
            u5a_phase_and_drop_controls().await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn media_resampled_native_primary_has_no_active_links_and_next_capture_survives() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.unwrap();
            let session = U5aPrimarySession::new(&server).await;
            let bridge = session.actor.agent.borrow().tool_bridge().clone();
            assert!(bridge.unregister_tool_by_name("alpha__lookup"));
            bridge
                .register_mcp_tools(
                    "alpha__lookup".into(),
                    U5aClientTool {
                        name: "alpha__lookup",
                        kind: xai_grok_tools::types::tool::ToolKind::ImageGen,
                        executions: session.executions.clone(),
                    },
                    Some(json!({"type":"object","properties":{},"additionalProperties":false})),
                )
                .unwrap();
            let count = xai_grok_tools::media_gen_limits::DEFAULT_MAX_PARALLEL_IMAGE_GEN * 2;
            server.enqueue_response(
                "/v1/messages",
                native_history_script(u5a_frames("tool_use", count)),
            );
            server.enqueue_response(
                "/v1/messages",
                native_history_script(u5a_frames("end_turn", 0)),
            );
            let (session, outcome, held) = u5a_observe_primary(session, "u5a-media", 2).await;
            assert!(outcome.is_ok());
            assert_eq!(held.len(), 2);
            assert_eq!(
                server.messages_request_count(),
                2,
                "real media policy performs one bounded resample"
            );
            assert_eq!(
                session.executions.load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            u5a_assert_rejected(&held[0], &u5a_disk_parts(&session));
            u5a_assert_usable(&session, 2).await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn length_exhausted_native_primary_has_no_active_links_and_next_capture_survives() {
    tokio::task::LocalSet::new().run_until(async {
        let server = MockInferenceServer::start().await.unwrap();
        let session = U5aPrimarySession::new(&server).await;
        let count = sampler_turn::MAX_OUTPUT_TOKEN_LIMIT_RETRIES as usize + 1;
        for _ in 0..count { server.enqueue_response("/v1/messages", native_history_script(u5a_frames("max_tokens", 1))); }
        let (session, outcome, held) = u5a_observe_primary(session, "u5a-length", count).await;
        assert!(outcome.is_err(), "real Length salvage cap retains its ordinary error");
        assert_eq!(held.len(), count);
        assert_eq!(server.messages_request_count(), count);
        let (_, _, active, ledger) = u5a_disk_parts(&session);
        assert!(active["view_links"].as_array().unwrap().iter().all(|entry| entry["source"]["response"].as_u64().unwrap() < (count - 1) as u64));
        assert!(ledger["transitions"].as_array().unwrap().iter().any(|entry| entry["primary_resolution"] == "Rejected"));
        u5a_assert_rejected(held.last().unwrap(), &u5a_disk_parts(&session));
        server.enqueue_response("/v1/messages", native_history_script(u5a_frames("end_turn", 0)));
        let (session, next, _) = u5a_observe_primary(session, "u5a-after-length", 1).await;
        assert!(next.is_ok());
        u5a_assert_usable(&session, count + 1).await;
    }).await;
}

type U5aParts = (Value, Value, Value, Value);

async fn u5a_observe_primary(
    mut session: U5aPrimarySession,
    request: &'static str,
    count: usize,
) -> (
    U5aPrimarySession,
    Result<TurnOutcome, acp::Error>,
    Vec<U5aParts>,
) {
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("exercise native primary resolution"))
        .await;
    let actor = session.actor.clone();
    let running = tokio::task::spawn_local(async move {
        actor
            .process_conversation_turn_with_recovery(
                request,
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
                &mut Default::default(),
            )
            .await
    });
    let mut held = Vec::new();
    for _ in 0..count {
        tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!running.is_finished());
        let parts = u5a_disk_parts(&session);
        let occurrence = parts.1["responses"].as_array().unwrap().last().unwrap()["occurrence"]
            .as_u64()
            .unwrap();
        assert!(
            parts.2["view_links"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["source"]["response"].as_u64().unwrap() != occurrence),
            "U5a source ACK must not publish active links before the primary decision"
        );
        held.push(parts);
        session.release_decision.add_permits(1);
    }
    let outcome = tokio::time::timeout(NATIVE_TIMEOUT, running)
        .await
        .unwrap()
        .unwrap();
    (session, outcome, held)
}

fn u5a_assert_rejected(before: &U5aParts, after: &U5aParts) {
    let response = before.1["responses"].as_array().unwrap().last().unwrap();
    let occurrence = response["occurrence"].as_u64().unwrap();
    assert_eq!(after.1["responses"][occurrence as usize], *response);
    let prefix = before.1["ordered_blocks"].as_array().unwrap();
    assert_eq!(
        &after.1["ordered_blocks"].as_array().unwrap()[..prefix.len()],
        prefix
    );
    assert!(
        after.2["view_links"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["source"]["response"].as_u64().unwrap() != occurrence)
    );
    let own: Vec<_> = after.3["accounting"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["source"]["response"].as_u64().unwrap() == occurrence)
        .collect();
    assert!(own.iter().all(|entry| entry["role"] == "SourceOnly"
        && entry["view_item"].is_null()
        && entry["view_digest"].is_null()));
    assert!(
        after.3["transitions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["occurrence"].as_u64() == Some(occurrence)
                && entry["primary_resolution"] == "Rejected"),
        "U5a rejected occurrence must carry its owned resolution"
    );
    assert!(
        after.3["lifecycle"]["waiting_clients"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["source"]["response"].as_u64() == Some(occurrence))
            .all(|entry| entry["delivery"] == "Unavailable")
    );
    let links = before.1["eligible_member_links"].as_array().unwrap();
    let witnesses = before.3["eligible_member_accounting"].as_array().unwrap();
    assert_eq!(
        &after.1["eligible_member_links"].as_array().unwrap()[..links.len()],
        links
    );
    assert_eq!(
        &after.3["eligible_member_accounting"].as_array().unwrap()[..witnesses.len()],
        witnesses
    );
}

async fn u5a_assert_usable(session: &U5aPrimarySession, responses: usize) {
    use crate::session::storage::StorageAdapter;
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let read = adapter
        .read_native_history(&session.actor.session_info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let full = adapter
        .load_session(&session.actor.session_info)
        .await
        .unwrap();
    let light = adapter
        .load_session_without_updates(&session.actor.session_info)
        .await
        .unwrap();
    assert_eq!(
        read.source.responses.len(),
        responses,
        "next real capture must be acknowledged, not just sent"
    );
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&light.chat_history).unwrap()
    );
    read.matches_history(&full.chat_history).unwrap();
    assert!(!read.active.view_links.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn context_full_native_primary_compaction_fails_closed_without_stale_links() {
    tokio::task::LocalSet::new().run_until(async {
        use crate::session::storage::StorageAdapter;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let server = MockInferenceServer::start().await.unwrap();
        let session = U5aPrimarySession::new(&server).await;
        session.actor.chat_state_handle.push_user_message_and_ack(ConversationItem::system("You are an offline primary-resolution test agent.")).await;
        session.actor.chat_state_handle.push_user_message_and_ack(ConversationItem::user("retained earlier work ".repeat(3000))).await;
        server.enqueue_response("/v1/messages", native_history_script(u5a_frames("end_turn", 0)));
        let (session, accepted, _) = u5a_observe_primary(session, "u5a-before-context-full", 1).await;
        assert!(accepted.is_ok());
        let before = session.actor.chat_state_handle.get_conversation().await;
        server.enqueue_response("/v1/messages", native_history_script(u5a_frames("model_context_window_exceeded", 1)));
        let (session, rejected, held) = u5a_observe_primary(session, "u5a-context-full", 1).await;
        assert!(matches!(rejected.as_ref().unwrap(), TurnOutcome::Completed { stop: CompletedStop::ContextWindowExceeded, .. }));
        u5a_assert_rejected(&held[0], &u5a_disk_parts(&session));
        let native_before = u5a_disk_parts(&session);
        let requests_before = server.requests().len();
        let ordinary_text = "ordinary continuation after successful context-full compaction";
        let ordinary_usage = xai_grok_sampling_types::TokenUsage {
            prompt_tokens: 11,
            completion_tokens: 7,
            total_tokens: 18,
            ..Default::default()
        };
        let mut expected_prompt = session.actor.chat_state_handle.try_get_prompt_usage().await.unwrap().unwrap();
        let mut expected_session = session.actor.chat_state_handle.try_get_session_usage().await.unwrap();
        for ledger in [&mut expected_prompt, &mut expected_session] {
            ledger.record_main_loop_call("u5a", &ordinary_usage, None, None);
        }
        let count = session.actor.compaction.count.load(std::sync::atomic::Ordering::Relaxed);
        assert!(session.actor.compaction.force_compact.load(std::sync::atomic::Ordering::Relaxed));
        server.enqueue_response("/v1/messages", native_history_script(vec![
            json!({"type":"message_start","message":{"id":"msg_compact_u5a","type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"## Task\nContinue the native primary test.\n## Progress\nThe earlier tool discovery completed; the context-full response was rejected.\n## Next\nAnswer the next request. Preserve the recorded ordinary outcome and do not execute the rejected client call. The two retained typed tool identities remain historical evidence and cannot authorize reuse after this successful history replacement. The summary represents completed earlier work, the source-only rejected occurrence, and the next user request. No file edits, external calls, or additional tasks are needed.\n".repeat(2)}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ]));
        let mut ordinary_frames = u5a_frames("end_turn", 0);
        let ordinary_block = ordinary_frames.iter_mut().find(|frame| frame["content_block"]["type"] == "text").unwrap();
        ordinary_block["content_block"]["text"] = json!(ordinary_text);
        server.enqueue_response("/v1/messages", native_history_script(ordinary_frames));
        session.release_decision.add_permits(1);
        session.actor.chat_state_handle.push_user_message_and_ack(ConversationItem::user("continue after the context-full response")).await;
        let result = tokio::time::timeout(Duration::from_secs(60), session.actor.process_conversation_turn_with_recovery("u5a-real-forced-compaction", None, None, None, &mut length_salvage::LengthSalvage::new(None), &mut Default::default())).await.unwrap();
        assert!(result.is_ok(), "ordinary forced compaction and following turn succeed");
        let requests = server.requests();
        let following = &requests[requests_before..];
        assert_eq!(
            following.iter().map(|entry| (entry.method.as_str(), entry.path.as_str())).collect::<Vec<_>>(),
            vec![("POST", "/v1/messages"), ("POST", "/v1/messages")],
            "R15 T5aF: compaction must be followed by exactly one ordinary dispatch"
        );
        let request_text = |body: &Value| {
            body["messages"].as_array().unwrap().iter()
                .flat_map(|message| message["content"].as_array().unwrap())
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>().join("\n")
        };
        let compaction_prompt = crate::session::helpers::session_compact::build_compaction_prompt(None, false);
        let compaction_request = request_text(following[0].body.as_ref().unwrap());
        let ordinary_request = request_text(following[1].body.as_ref().unwrap());
        assert!(compaction_request.ends_with(&compaction_prompt), "first dispatch is the real summarization request");
        assert!(!ordinary_request.contains(&compaction_prompt));
        assert!(ordinary_request.contains("Continue the native primary test."), "next dispatch consumes the installed summary");
        assert!(ordinary_request.contains("continue after the context-full response"));
        assert!(matches!(result.unwrap(), TurnOutcome::Completed {
            stop: CompletedStop::EndTurn, tools_called, structured_output: None,
        } if tools_called.is_empty()), "scripted ordinary terminal and dispatch result are preserved");
        assert_eq!(session.actor.chat_state_handle.get_last_turn_usage().await, Some(ordinary_usage));
        let without_latency = |mut ledger: xai_chat_state::usage::UsageLedger| {
            ledger.totals.api_duration_ms = 0;
            for totals in ledger.by_model.values_mut() {
                totals.api_duration_ms = 0;
            }
            ledger
        };
        assert_eq!(without_latency(session.actor.chat_state_handle.try_get_prompt_usage().await.unwrap().unwrap()), without_latency(expected_prompt), "ordinary prompt accounting matches the scripted usage");
        assert_eq!(without_latency(session.actor.chat_state_handle.try_get_session_usage().await.unwrap()), without_latency(expected_session), "ordinary session accounting matches the scripted usage");
        assert!(matches!(rejected.as_ref().unwrap(), TurnOutcome::Completed {
            stop: CompletedStop::ContextWindowExceeded, tools_called, structured_output: None,
        } if tools_called.is_empty()), "compaction leaves the earlier typed context-full outcome unchanged");
        assert!(!session.actor.compaction.force_compact.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(session.actor.compaction.count.load(std::sync::atomic::Ordering::Relaxed), count + 1, "the real main path successfully compacted");
        let after = session.actor.chat_state_handle.get_conversation().await;
        let ordinary_assistant = after.iter().rev().find_map(|item| match item {
            ConversationItem::Assistant(assistant) => Some(assistant),
            _ => None,
        }).unwrap();
        assert_eq!(ordinary_assistant.content.as_ref(), ordinary_text, "the queued ordinary response was consumed and recorded");
        assert!(ordinary_assistant.tool_calls.is_empty());
        assert_ne!(serde_json::to_value(&after[..before.len().min(after.len())]).unwrap(), serde_json::to_value(&before).unwrap(), "successful compaction rewrites the retained prefix");
        // formal ruling (lab 677c222): under B_anchor the compaction commits. The authority
        // advanced, the old checkpoint's blobs are still present, and no link is stale.
        assert_ne!(u5a_disk_parts(&session).0, native_before.0, "the compaction advanced the native record");
        for part in ["source", "active", "ledger"] {
            let _ = native_blob(session.directory.path(), &native_before.0[part]);
        }
        let live = session.actor.chat_state_handle.read_native_history().await
            .unwrap_or_else(|error| panic!("the compaction must commit under B_anchor; error={error:?}"))
            .checkpoint.unwrap();
        assert!(live.matches_history(&after).is_ok(), "the live checkpoint describes the compacted history");
        for link in &live.active.view_links {
            let index = link.view_item.unwrap() as usize;
            assert_eq!(link.view_digest, after.get(index).map(kpw_item_digest), "a stale link at {index}");
        }
        let (respond_to, flushed) = tokio::sync::oneshot::channel();
        session.persistence.tx.send(PersistenceMsg::FlushAndAck { respond_to }).unwrap();
        tokio::time::timeout(NATIVE_TIMEOUT, flushed).await.unwrap().unwrap().unwrap();
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
        assert_eq!(adapter.read_native_history(&session.actor.session_info).await.unwrap().checkpoint.unwrap().bytes, live.bytes);
        let _ = NativeUnavailable::StaleHistory;
        let full = adapter.load_session(&session.actor.session_info).await.unwrap();
        let light = adapter.load_session_without_updates(&session.actor.session_info).await.unwrap();
        assert_eq!(serde_json::to_value(&full.chat_history).unwrap(), serde_json::to_value(&light.chat_history).unwrap());
        let persisted_assistant = full.chat_history.iter().rev().find_map(|item| match item {
            ConversationItem::Assistant(assistant) => Some(assistant),
            _ => None,
        }).unwrap();
        assert_eq!(serde_json::to_value(persisted_assistant).unwrap(), serde_json::to_value(ordinary_assistant).unwrap(), "the scripted ordinary assistant survives real disk reload");
        assert_eq!(session.executions.load(std::sync::atomic::Ordering::SeqCst), 0);
    }).await;
}

async fn u5a_disk_controls() {
    use xai_chat_state::persistence::native::{NativeAppendAck, NativePrimaryDecision};
    use xai_grok_sampling_types::conversation::native_search_history::{
        NativeCaptureLease, NativeUnavailable,
    };
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent;
        let server = MockInferenceServer::start().await.unwrap();
        let mut session = U5aPrimarySession::new(&server).await;
        let handle = session.actor.chat_state_handle.clone();
        handle
            .push_user_message_and_ack(ConversationItem::user(
                "observe the first primary-resolution reply",
            ))
            .await;
        let lineage = handle.read_native_history().await.unwrap().lineage;
        let request_id = xai_grok_sampler::RequestId::random();
        let lease = handle
            .begin_native_primary_capture(lineage, request_id.as_str().into(), 1, None)
            .await
            .unwrap();
        let config = xai_grok_sampler::SamplerConfig {
            base_url: server.url(),
            model: "u5a".into(),
            api_key: Some("u5a-loopback".into()),
            api_backend: xai_grok_sampler::ApiBackend::Messages,
            max_completion_tokens: Some(4096),
            max_retries: Some(0),
            ..Default::default()
        };
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let sampler = xai_grok_sampler::SamplerActor::spawn(
            config.clone(),
            xai_grok_sampler::RetryPolicy {
                max_retries: 0,
                ..Default::default()
            },
            events,
        );
        server.enqueue_response(
            "/v1/messages",
            native_history_script(u5a_frames("end_turn", 0)),
        );
        let sampled = tokio::time::timeout(
            NATIVE_TIMEOUT,
            sampler.submit_and_collect_with_native_capture(
                request_id,
                xai_grok_sampling_types::ConversationRequest {
                    items: handle.get_conversation().await,
                    ..Default::default()
                },
                config,
                lease.clone(),
            ),
        )
        .await
        .unwrap();
        assert!(sampled.result.is_ok());
        let mut source_acks = 0;
        loop {
            let event = tokio::time::timeout(NATIVE_TIMEOUT, received.recv())
                .await
                .unwrap()
                .unwrap();
            if let xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                request_id,
                lease: issued,
                evidence,
            } = event
            {
                assert!(issued.same_lease(&lease));
                let end = matches!(&evidence, NativeEvidenceEvent::End);
                let ack = handle
                    .append_native_evidence(request_id.as_str().into(), issued, evidence)
                    .await
                    .unwrap();
                if end {
                    assert_eq!(ack, NativeAppendAck::Released);
                    break;
                }
                assert!(matches!(ack, NativeAppendAck::Applied { .. }));
                source_acks += 1;
            }
        }
        assert_eq!(source_acks, 1);
        let before = u5a_disk_parts(&session);
        assert_eq!(before.3["transitions"][0]["primary_resolution"], "Pending");
        session
            .gate_enabled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut reply = tokio::task::spawn_local(async move {
            handle
                .resolve_native_primary(lease, NativePrimaryDecision::Rejected)
                .await
        });
        let write = tokio::time::timeout(NATIVE_TIMEOUT, session.resolution_writes.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut reply)
                .await
                .is_err(),
            "U5a primary resolution reply cannot precede the held real disk operation"
        );
        assert_eq!(
            session
                .resolution_ack_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(u5a_disk_parts(&session).0, before.0);
        session.resolution_gate.add_permits(1);
        let ack = tokio::time::timeout(NATIVE_TIMEOUT, reply)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(ack, NativeAppendAck::Applied { .. }));
        assert_eq!(
            session
                .resolution_ack_count
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the real adapter acknowledges exactly one forwarded first resolution"
        );
        assert!(session.resolution_writes.try_recv().is_err());
        assert_eq!(
            write.checkpoint.record.generation,
            u5a_disk_parts(&session).0["generation"].as_u64().unwrap()
        );
    }
    for reject in [false, true] {
        let server = MockInferenceServer::start().await.unwrap();
        let mut session = U5aPrimarySession::new(&server).await;
        server.enqueue_response(
            "/v1/messages",
            native_history_script(u5a_frames(
                if reject { "refusal" } else { "end_turn" },
                usize::from(reject),
            )),
        );
        session
            .gate_enabled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(
                "hold the real primary-resolution write",
            ))
            .await;
        let actor = session.actor.clone();
        let running = tokio::task::spawn_local(async move {
            actor
                .process_conversation_turn_with_recovery(
                    "u5a-held-disk",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                    &mut Default::default(),
                )
                .await
        });
        tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
            .await
            .unwrap()
            .unwrap();
        let before = u5a_disk_parts(&session);
        session.release_decision.add_permits(1);
        let write = tokio::time::timeout(NATIVE_TIMEOUT, session.resolution_writes.recv())
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !running.is_finished(),
            "U5a primary success cannot precede the held real disk operation"
        );
        assert_eq!(
            session
                .resolution_ack_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            u5a_disk_parts(&session).0,
            before.0,
            "held operation has not changed disk authority"
        );
        session.resolution_gate.add_permits(1);
        assert!(
            tokio::time::timeout(NATIVE_TIMEOUT, running)
                .await
                .unwrap()
                .unwrap()
                .is_ok()
        );
        assert_eq!(
            session
                .resolution_ack_count
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the real adapter acknowledges exactly one forwarded resolution"
        );
        assert_eq!(
            write.checkpoint.record.generation,
            u5a_disk_parts(&session).0["generation"].as_u64().unwrap()
        );
        let response = &write.checkpoint.source.responses[0];
        let foreign = NativeCaptureLease::issue(
            response.request.clone(),
            response.request.clone(),
            1,
            response.lease,
            1024,
        );
        assert!(
            session
                .actor
                .chat_state_handle
                .resolve_native_primary(
                    foreign,
                    if reject {
                        NativePrimaryDecision::Rejected
                    } else {
                        NativePrimaryDecision::Committed
                    }
                )
                .await
                .is_err(),
            "foreign capability cannot resolve another lease"
        );
        let _ = (NativeAppendAck::Unchanged, NativeUnavailable::StaleHistory);
    }
}

async fn u5a_resolution_failure_controls() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    for fail_before_write in [false, true] {
        let server = MockInferenceServer::start().await.unwrap();
        let mut session = U5aPrimarySession::new(&server).await;
        session
            .gate_enabled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        session
            .lose_resolution_reply
            .store(!fail_before_write, std::sync::atomic::Ordering::SeqCst);
        server.enqueue_response(
            "/v1/messages",
            native_history_script(u5a_frames("refusal", 1)),
        );
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(
                "preserve rejection when native disk acknowledgement fails",
            ))
            .await;
        let actor = session.actor.clone();
        let running = tokio::task::spawn_local(async move {
            actor
                .process_conversation_turn_with_recovery(
                    "u5a-failed-ack",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                    &mut Default::default(),
                )
                .await
        });
        tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
            .await
            .unwrap()
            .unwrap();
        let before = u5a_disk_parts(&session);
        session.release_decision.add_permits(1);
        tokio::time::timeout(NATIVE_TIMEOUT, session.resolution_writes.recv())
            .await
            .unwrap()
            .unwrap();
        let lock = if fail_before_write {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(
                    session
                        .directory
                        .path()
                        .join("native_history/transaction.lock"),
                )
                .unwrap();
            fs2::FileExt::try_lock_exclusive(&file).unwrap();
            Some(file)
        } else {
            None
        };
        session.resolution_gate.add_permits(1);
        let outcome = tokio::time::timeout(NATIVE_TIMEOUT, running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                outcome,
                TurnOutcome::Completed {
                    stop: CompletedStop::Refusal(_),
                    ..
                }
            ),
            "native resolution failure does not replace the ordinary refusal"
        );
        if let Some(file) = lock {
            // While the lock still blocks disk reads, FIFO reload cannot finish so the actor stays
            // failed closed (`Indeterminate`).
            assert!(
                matches!(
                    session.actor.chat_state_handle.read_native_history().await,
                    Err(NativeUnavailable::Indeterminate)
                ),
                "lost or failed native acknowledgement stays unavailable while disk is unreachable"
            );
            fs2::FileExt::unlock(&file).unwrap();
            assert_eq!(u5a_disk_parts(&session).0, before.0);
        }
        // Owner policy (3:03 PM ET): once disk is reachable behind the FIFO barrier, unknown-outcome
        // `Indeterminate` reloads disk, C4 rejects any orphaned Pending primary, and clears
        // `unavailable` with no fabricated active links.
        let recovered = session
            .actor
            .chat_state_handle
            .read_native_history()
            .await
            .expect("owner policy: FIFO-barriered re-read recovers after unknown-outcome primary ack failure");
        let checkpoint = recovered.checkpoint.expect("recovered checkpoint");
        assert!(
            !checkpoint.ledger.transitions.iter().any(|t| {
                t.get("primary_resolution").and_then(|v| v.as_str()) == Some("Pending")
            }),
            "C4 must leave no orphaned Pending primary after recovery"
        );
        assert!(
            checkpoint.active.view_links.is_empty(),
            "rejected primary must never fabricate active view links"
        );
        assert_eq!(
            session.executions.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(server.messages_request_count(), 1);
    }
}

async fn u5a_independent_reader_control(session: &U5aPrimarySession) {
    use crate::session::storage::StorageAdapter;
    use xai_chat_state::persistence::native::{NativeCheckpoint, digest};
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let directory = session.directory.path().join("native_history");
    let original_authority = std::fs::read(directory.join("authority.json")).unwrap();
    let original_record = std::fs::read(directory.join("current.json")).unwrap();
    let mut record: Value = serde_json::from_slice(&original_record).unwrap();
    let mut ledger = native_blob(session.directory.path(), &record["ledger"]);
    assert_eq!(ledger["accounting"][0]["role"], "SourceOnly");
    ledger["accounting"][0]["role"] = json!("sourceOnly");
    let put = |kind: &str, value: &Value| {
        let bytes = serde_json::to_vec(value).unwrap();
        let digest = digest(&bytes);
        std::fs::write(
            directory.join("blobs").join(format!("{digest}.json")),
            &bytes,
        )
        .unwrap();
        json!({"kind":kind,"byte_len":bytes.len(),"digest":digest})
    };
    let reference = put("ledger", &ledger);
    assert_eq!(reference["byte_len"], record["ledger"]["byte_len"]);
    record["ledger"] = reference;
    let checkpoint = put("checkpoint", &record);
    assert_eq!(checkpoint["byte_len"], original_record.len());
    let mut authority: Value = serde_json::from_slice(&original_authority).unwrap();
    authority["checkpoint"] = checkpoint;
    let bytes = serde_json::to_vec(&record).unwrap();
    std::fs::write(directory.join("current.json"), &bytes).unwrap();
    std::fs::write(
        directory.join("authority.json"),
        serde_json::to_vec(&authority).unwrap(),
    )
    .unwrap();
    let decoded = NativeCheckpoint::decode(bytes, |reference| {
        std::fs::read(
            directory
                .join("blobs")
                .join(format!("{}.json", reference.digest)),
        )
        .map_err(|_| NativeUnavailable::InvalidReference)
    });
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let full = adapter.load_session(&session.actor.session_info).await;
    let light = adapter
        .load_session_without_updates(&session.actor.session_info)
        .await;
    std::fs::write(directory.join("authority.json"), original_authority).unwrap();
    std::fs::write(directory.join("current.json"), original_record).unwrap();
    assert!(
        decoded.is_err() && full.is_err() && light.is_err(),
        "non-owned accounting change is rejected by the independent reader"
    );
    assert!(
        adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .is_some()
    );
}

async fn u5a_phase_and_drop_controls() {
    use crate::session::storage::StorageAdapter;
    for drop_primary in [false, true] {
        let server = MockInferenceServer::start().await.unwrap();
        let mut session = U5aPrimarySession::new(&server).await;
        server.enqueue_response(
            "/v1/messages",
            native_history_script(u5a_frames("refusal", 1)),
        );
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(
                "invalidate only the native primary owner",
            ))
            .await;
        let actor = session.actor.clone();
        let running = tokio::task::spawn_local(async move {
            actor
                .process_conversation_turn_with_recovery(
                    "u5a-phase",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                    &mut Default::default(),
                )
                .await
        });
        tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
            .await
            .unwrap()
            .unwrap();
        let before = u5a_disk_parts(&session);
        assert!(before.2["view_links"].as_array().unwrap().is_empty());
        if drop_primary {
            running.abort();
            assert!(matches!(running.await, Err(error) if error.is_cancelled()));
            session.release_decision.add_permits(1);
        } else {
            let generation = session.actor.turn_phases.current_generation();
            session.actor.turn_phases.start();
            assert_ne!(session.actor.turn_phases.current_generation(), generation);
            session.release_decision.add_permits(1);
            let outcome = tokio::time::timeout(NATIVE_TIMEOUT, running)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(
                outcome,
                TurnOutcome::Completed {
                    stop: CompletedStop::Refusal(_),
                    ..
                }
            ));
        }
        session.actor.chat_state_handle.get_conversation().await;
        let (respond_to, flushed) = tokio::sync::oneshot::channel();
        session
            .persistence
            .tx
            .send(PersistenceMsg::FlushAndAck { respond_to })
            .unwrap();
        tokio::time::timeout(NATIVE_TIMEOUT, flushed)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            u5a_disk_parts(&session),
            before,
            "a dropped or stale-phase primary cannot resolve or publish its retained source"
        );
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        );
        let read = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert!(read.active.view_links.is_empty());
        let full = adapter
            .load_session(&session.actor.session_info)
            .await
            .unwrap();
        let light = adapter
            .load_session_without_updates(&session.actor.session_info)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        read.matches_history(&full.chat_history).unwrap();
        assert_eq!(
            session.executions.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(server.messages_request_count(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_pin_and_selected_all_kinds() {
    use xai_grok_sampling_types::conversation::native_search_history::{
        NativeBoundPreparation, NativeHistoryBoundary, NativeHistoryRequirement,
        NativePreparationGrant, NativeUnavailable,
    };
    use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
    tokio::task::LocalSet::new().run_until(async {
        assert_eq!(w01_production_observations().await, w01_parent_expected(),
            "whole parsed production-default bodies and shell outcomes must match the unchanged parent");
        // ---- leg 1: an uncaptured bound build refuses before any effect ----
        // A missing capture is NOT Inactive; the handle must refuse before the
        // command is queued and the actor must never run its builder for it.
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
        let session = NativeHistorySession::new(&server).await;
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user("uncaptured bound build"))
            .await;
        let uncaptured = xai_chat_state::NativeToolCandidates::builtins_only(Vec::new());
        let built = session
            .actor
            .chat_state_handle
            .build_request_with_binding(
                uncaptured,
                None,
                false,
                None,
                session.actor.session_id_string(),
                "waj2-u8-missing-entry".into(),
            )
            .await;
        assert!(
            built.is_none(),
            "a bound build without an explicitly captured history entry must refuse, \
             never alias the missing entry to Inactive"
        );
        assert_eq!(
            server.messages_request_count(),
            0,
            "the refusal must not reach the wire"
        );
        drop(session);

        // ---- leg 2: the production default is Inactive, and the DEFAULT route
        // still produces the ordinary send/body/terminal through the real turn.
        // This is the arm the CF-EARLY-NATIVE and CF-NO-PLAN-REFUSAL faults
        // must break: flipping the sole mode, or refusing at the owned
        // explicit-Inactive adapter, turns this ordinary completion into a
        // failed turn with zero HTTP sends. No constant assertion is doing the
        // work here. ----
        // Every discovery kind must survive the guarded build untouched (A-26),
        // on a request whose requirement was captured explicitly as Inactive.
        let server = MockInferenceServer::start().await.unwrap();
        let session = NativeHistorySession::new(&server).await;
        let discovery_kinds = [
            json!({"type":"tool_search_call","id":"tsc_w01_call","call_id":"call_w01",
                   "execution":"client","status":"completed","arguments":{"query":"kinds"}}),
            json!({"type":"tool_search_output","id":"tso_w01_call","call_id":"call_w01",
                   "execution":"client","status":"completed","tools":[]}),
            json!({"type":"server_tool_use","id":"srvtoolu_w01","name":"tool_search_tool_regex",
                   "input":{"query":"kinds"},"status":"completed"}),
            json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_w01","status":"completed",
                   "content":{"type":"tool_search_tool_search_result","tool_references":[]}}),
        ];
        session
            .actor
            .chat_state_handle
            .push_user_messages_batch_and_ack(
                discovery_kinds
                    .iter()
                    .map(|raw| {
                        ConversationItem::Discovery {
                            item: ToolSearchItem::from_wire(raw.clone()).unwrap(),
                        }
                    })
                    .collect(),
            )
            .await;
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user("kinds after discovery"))
            .await;
        let (all_kinds, _) = session
            .actor
            .chat_state_handle
            .build_request_with_binding(
                xai_chat_state::NativeToolCandidates::builtins_only(Vec::new())
                    .with_history_entry(
                        xai_chat_state::NativeHistoryEntry::send_only(
                            NativeHistoryRequirement::Inactive,
                        ),
                    )
                    .expect("fresh candidates carry no entry"),
                None,
                false,
                None,
                session.actor.session_id_string(),
                "waj2-u8-all-kinds".into(),
            )
            .await
            .expect("a captured Inactive entry builds with every discovery kind present");
        let sent_kinds = serde_json::to_value(&all_kinds.items).unwrap().to_string();
        for raw in &discovery_kinds {
            let tag = raw["type"].as_str().unwrap();
            assert!(
                sent_kinds.contains(tag),
                "the guarded build must retain the discovery kind {tag}"
            );
        }
        assert_eq!(
            all_kinds.native_bound_preparation,
            None,
            "all-kinds on the Inactive route still returns no preparation"
        );
        drop(session);

        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
        let session = NativeHistorySession::new(&server).await;
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user("find the account"))
            .await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(60),
            session.actor.process_conversation_turn_with_recovery(
                "waj2-u8-production-default",
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
                &mut Default::default(),
            ),
        )
        .await
        .expect("production-default turn deadline")
        .expect("the unmodified production default must complete the ordinary turn");
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "the default route stays the ordinary completion"
        );
        assert_eq!(
            server.messages_request_count(),
            1,
            "the default route performs exactly the ordinary send"
        );
        let rendered = serde_json::to_value(server.request_bodies()).unwrap().to_string();
        assert!(
            !rendered.contains("native_bound_preparation"),
            "the host-only preparation must never reach the wire body"
        );

        // ---- leg 3: explicit Inactive parity — the caller keeps its entry
        // while the returned preparation stays None, so the bound request
        // Debug equals the legacy request Debug exactly. ----
        let legacy = session
            .actor
            .chat_state_handle
            .build_request(
                Vec::new(),
                None,
                false,
                None,
                session.actor.session_id_string(),
                "waj2-u8-parity".into(),
            )
            .await
            .expect("legacy build");
        let inactive_entry = xai_chat_state::NativeHistoryEntry::send_only(
            NativeHistoryRequirement::Inactive,
        );
        let (bound, _binding) = session
            .actor
            .chat_state_handle
            .build_request_with_binding(
                xai_chat_state::NativeToolCandidates::builtins_only(Vec::new())
                    .with_history_entry(inactive_entry.clone())
                    .expect("fresh candidates carry no entry"),
                None,
                false,
                None,
                session.actor.session_id_string(),
                "waj2-u8-parity".into(),
            )
            .await
            .expect("explicit Inactive bound build");
        assert_eq!(
            bound.native_bound_preparation,
            None,
            "the Inactive route returns no preparation"
        );
        assert_eq!(
            inactive_entry.requirement(),
            NativeHistoryRequirement::Inactive,
            "the caller retains its explicit entry even though the preparation is None"
        );
        assert_eq!(
            format!("{bound:?}"),
            format!("{legacy:?}"),
            "an explicit Inactive bound request must preserve the legacy request Debug"
        );

        // ---- leg 4: the requirement is independent of the optional
        // identity/plan. Identity-destroying transforms keep the captured
        // entry byte-for-byte, and a fork transfer retains it. ----
        let specs = vec![xai_grok_sampling_types::ToolSpec {
            name: "waj2_u8_tool".into(),
            description: Some("candidate under transform".into()),
            parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
            exposure: xai_grok_sampling_types::ToolExposure::Immediate,

            namespace: None,
        }];
        let captured = xai_chat_state::NativeToolCandidates::builtins_only(specs.clone())
            .with_history_entry(inactive_entry.clone())
            .expect("fresh candidates carry no entry");
        let mapped = captured
            .clone()
            .map_specs(|mut values| {
                values.extend(values.clone());
                values
            });
        let filtered = captured.clone().filter_positions(&[0, 0]);
        let forked = captured
            .clone()
            .replace_specs_without_identity(Vec::new());
        for (shape, candidates) in [
            ("map_specs", mapped),
            ("ambiguous filter", filtered),
            ("fork replacement", forked),
        ] {
            let entry = candidates
                .history_entry()
                .unwrap_or_else(|_| panic!("{shape} must retain the captured entry"));
            assert_eq!(
                entry,
                &inactive_entry,
                "{shape} must retain the captured entry byte-for-byte"
            );
        }
        let (empty_specs, _identity, _entry, _generation, _drops) = captured
            .clone()
            .replace_specs_without_identity(Vec::new())
            .select_for_bound_build(
                &session.actor.chat_state_handle.get_sampling_config().await.unwrap(),
            )
            .expect("a fork-replaced empty candidate set still builds with its entry");
        assert!(
            empty_specs.is_empty(),
            "no-Discovery candidates stay empty rather than inventing tools"
        );
        let (no_discovery_request, _) = session
            .actor
            .chat_state_handle
            .build_request_with_binding(
                xai_chat_state::NativeToolCandidates::builtins_only(Vec::new())
                    .with_history_entry(inactive_entry.clone())
                    .expect("fresh candidates carry no entry"),
                None,
                false,
                None,
                session.actor.session_id_string(),
                "waj2-u8-no-discovery".into(),
            )
            .await
            .expect("an explicit entry is required even for empty/no-Discovery candidates");
        assert_eq!(
            no_discovery_request.native_bound_preparation,
            None,
            "empty/no-Discovery on the Inactive route still returns no preparation"
        );

        // ---- leg 5: the capture is write-once. A second attachment — even
        // the same value — refuses rather than silently re-deciding. ----
        let double = captured
            .clone()
            .with_history_entry(inactive_entry.clone());
        assert_eq!(
            double.err(),
            Some(NativeUnavailable::InvalidReference),
            "a second history-entry attachment must refuse"
        );

        // ---- leg 6: the Selected non-KEEP control. Selected without a
        // preparation is a genuine inconsistency and the owned adapter
        // refuses it; Selected with a preparation passes; Inactive never
        // consults the preparation. The Selected *positive send* closes on
        // the joint U9 readiness bytes, not here. ----
        let selected_entry = xai_chat_state::NativeHistoryEntry::send_only(
            NativeHistoryRequirement::Selected,
        );
        assert_eq!(
            super::switch_projection::native_history_inactive_adapter(&selected_entry, None),
            Err(NativeUnavailable::Incomplete),
            "Selected with no preparation must refuse at the owned adapter"
        );
        let preparation = NativeBoundPreparation::issued(
            NativeHistoryRequirement::Selected,
            NativePreparationGrant::SendOnly,
            "waj2-u8-selected".into(),
            NativeHistoryBoundary {
                items: 0,
                digest: "0".repeat(64),
            },
            xai_grok_sampling_types::conversation::native_search_history::NativeHistoryTransformMapping::checked(
                NativeHistoryBoundary { items: 0, digest: "0".repeat(64) },
                NativeHistoryBoundary { items: 0, digest: "0".repeat(64) },
                Vec::new(),
            ).expect("empty shape fixture has complete mapping"),
            None,
            None,
            1,
            1,
        );
        assert_eq!(
            super::switch_projection::native_history_inactive_adapter(
                &selected_entry,
                Some(&preparation)
            ),
            Ok(()),
            "Selected with its preparation is the shape U9 will produce"
        );
        assert_eq!(
            super::switch_projection::native_history_inactive_adapter(&inactive_entry, None),
            Ok(()),
            "Inactive never consults the preparation"
        );
        assert_eq!(
            super::switch_projection::native_history_inactive_adapter(
                &inactive_entry,
                Some(&preparation)
            ),
            Ok(()),
            "an unexpected preparation must not turn Inactive into a failure at this \
             adapter — the sampler send check owns the Inactive-with-plan refusal"
        );
        native_late_a_first_b_scenario("missing-plan").await;
        native_late_a_first_b_scenario("pass").await;
    })
    .await;
}

/// waj2-U8 transport precondition: a bound build now needs an explicitly
/// captured entry. These fixtures drive the legacy-equivalent route, so they
/// attach Inactive/SendOnly; every assertion stays as written.
fn u8_inactive_entry() -> xai_chat_state::NativeHistoryEntry {
    xai_chat_state::NativeHistoryEntry::send_only(
        xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive,
    )
}

fn u8_with_entry(
    candidates: xai_chat_state::NativeToolCandidates,
) -> xai_chat_state::NativeToolCandidates {
    candidates
        .with_history_entry(u8_inactive_entry())
        .expect("freshly built candidates carry no entry")
}

fn w01_discovery_cases() -> Vec<(&'static str, Vec<ConversationItem>)> {
    use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
    let raw = vec![
        json!({"type":"tool_search_call","id":"tsc_w01_call","call_id":"call_w01",
            "execution":"client","status":"completed","arguments":{"query":"kinds"}}),
        json!({"type":"tool_search_output","id":"tso_w01_call","call_id":"call_w01",
            "execution":"client","status":"completed","tools":[]}),
        json!({"type":"server_tool_use","id":"srvtoolu_w01","name":"tool_search_tool_regex",
            "input":{"query":"kinds"},"status":"completed"}),
        json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_w01","status":"completed",
            "content":{"type":"tool_search_tool_search_result","tool_references":[]}}),
    ];
    let discovery: Vec<_> = raw
        .into_iter()
        .map(|raw| ConversationItem::Discovery {
            item: ToolSearchItem::from_wire(raw).unwrap(),
        })
        .collect();
    let mut cases = vec![
        ("empty-no-discovery", Vec::new()),
        (
            "ordinary-no-discovery",
            vec![ConversationItem::assistant("ordinary history")],
        ),
        ("all-four-non-keep", discovery.clone()),
    ];
    for (name, item) in [
        "responses-call",
        "responses-output",
        "messages-call",
        "messages-output",
    ]
    .into_iter()
    .zip(discovery)
    {
        cases.push((name, vec![item]));
    }
    let item = |raw| ConversationItem::Discovery {
        item: ToolSearchItem::from_wire(raw).unwrap(),
    };
    cases.push((
        "messages-error",
        vec![item(json!({"type":"tool_search_tool_result",
        "tool_use_id":"srvtoolu_error","status":"completed","is_error":true,
        "content":{"type":"tool_search_tool_search_result","tool_references":[]}}))],
    ));
    cases.push((
        "responses-pending",
        vec![item(json!({"type":"tool_search_call",
        "id":"tsc_pending","call_id":"call_pending","execution":"client",
        "status":"in_progress","arguments":{"query":"pending"}}))],
    ));
    cases.push(("mixed-ordinary-native", vec![ConversationItem::assistant("ordinary before discovery"),
        item(json!({"type":"server_tool_use","id":"srvtoolu_mixed","name":"tool_search_tool_regex",
            "input":{"query":"mixed"},"status":"completed"})),
        ConversationItem::assistant("ordinary after discovery")]));
    cases
}

async fn w01_production_observations() -> Value {
    let mut observations = serde_json::Map::new();
    for (name, items) in w01_discovery_cases() {
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response(
            "/v1/messages",
            native_history_script(native_history_frames()),
        );
        let session = NativeHistorySession::new(&server).await;
        session
            .actor
            .chat_state_handle
            .push_user_messages_batch_and_ack(items)
            .await;
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(
                "W01 production-default account question",
            ))
            .await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(60),
            session.actor.process_conversation_turn_with_recovery(
                "w01-production-default",
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
                &mut Default::default(),
            ),
        )
        .await
        .expect("W01 production-default deadline")
        .expect("W01 production-default ordinary completion");
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        r14_flush_native_session(&session).await;
        let bodies = serde_json::to_value(server.request_bodies()).unwrap();
        let events = session.observed.lock().unwrap();
        let completed = events
            .iter()
            .filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Completed { .. }))
            .count();
        let failed = events
            .iter()
            .filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Failed { .. }))
            .count();
        let retries = events
            .iter()
            .filter(|event| matches!(event, xai_grok_sampler::SamplingEvent::Retrying { .. }))
            .count();
        let ended = session
            .native_ended
            .load(std::sync::atomic::Ordering::SeqCst);
        drop(events);
        let state = session.actor.state.lock().await;
        let held = state.hook_block_held();
        let edit_holds = state.edit_holds.len();
        drop(state);
        observations.insert(
            name.to_string(),
            json!({
                "bodies": bodies,
                "shell": {
                    "outcome":"Completed", "requests":server.messages_request_count(),
                    "completed_events":completed, "failed_events":failed, "retry_events":retries,
                    "native_end_drained":ended, "hook_block_held":held, "edit_holds":edit_holds,
                },
            }),
        );
    }
    Value::Object(observations)
}

fn w01_expected_user_id() -> String {
    use sha2::{Digest, Sha256};
    #[cfg(unix)]
    let identity = {
        let mut buffer = vec![0u8; 1024];
        // The passwd result points into the live scratch buffer.
        let name = unsafe {
            let mut passwd: libc::passwd = std::mem::zeroed();
            let mut result: *mut libc::passwd = std::ptr::null_mut();
            let status = libc::getpwuid_r(
                libc::geteuid(),
                &mut passwd,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            );
            assert_eq!(status, 0);
            assert!(!result.is_null());
            assert!(!passwd.pw_name.is_null());
            std::ffi::CStr::from_ptr(passwd.pw_name)
                .to_str()
                .unwrap()
                .to_owned()
        };
        name
    };
    #[cfg(not(unix))]
    let identity = {
        let name = std::env::var("USERNAME").unwrap();
        std::env::var("USERDOMAIN")
            .map_or_else(|_| name.clone(), |domain| format!("{domain}\\{name}"))
    };
    format!(
        "{:x}",
        Sha256::digest(format!("grok-responses:metadata-user-id:v1:{identity}"))
    )
}

fn w01_parent_expected() -> Value {
    let mut expected: Value = serde_json::from_str(r###"{"empty-no-discovery":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"ordinary-no-discovery":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"ordinary history"}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"all-four-non-keep":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search] \"kinds\""},{"type":"text","text":"[tool_search results] 0 tools"},{"type":"text","text":"[tool_search] \"kinds\""},{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"responses-call":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search] \"kinds\""},{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"responses-output":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"messages-call":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search] \"kinds\""}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"messages-output":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"messages-error":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"responses-pending":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search] \"pending\""},{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}},"mixed-ordinary-native":{"bodies":[{"model":"test","messages":[{"role":"user","content":[{"type":"text","text":"[Continue]","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"ordinary before discovery"},{"type":"text","text":"[tool_search] \"mixed\""},{"type":"text","text":"ordinary after discovery"}]},{"role":"user","content":[{"type":"text","text":"W01 production-default account question","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"stream":true,"metadata":{"user_id":"3bb0043ea6227e7cb2e918da9aaa6dd78d5a9847c9aef422a9b814ad4776b61c"}}],"shell":{"outcome":"Completed","requests":1,"completed_events":1,"failed_events":0,"retry_events":0,"native_end_drained":true,"hook_block_held":false,"edit_holds":0}}}"###).unwrap();
    let user_id = w01_expected_user_id();
    for case in expected.as_object_mut().unwrap().values_mut() {
        for body in case["bodies"].as_array_mut().unwrap() {
            body["metadata"]["user_id"] = Value::String(user_id.clone());
        }
    }
    expected
}

struct NativeProjectionBarrier {
    released: std::sync::Mutex<bool>,
    changed: std::sync::Condvar,
}

impl NativeProjectionBarrier {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn wait(&self) {
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.changed.wait(released).unwrap();
        }
    }
}

struct NativeProjectionBarrierRelease(Arc<NativeProjectionBarrier>);

impl Drop for NativeProjectionBarrierRelease {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn late_a_first_messages_b_waits_for_compound_ack() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for case in ["pass", "held", "failure", "lost"] {
                native_late_a_first_b_scenario(case).await;
            }
        })
        .await;
}

pub(crate) async fn native_late_a_first_b_scenario(case: &str) -> Value {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    use xai_grok_test_support::{InferenceEndpoint, InferenceRequestMatcher};
    let fail_barrier = Arc::new(std::sync::atomic::AtomicBool::new(case == "failure"));
    let fail = fail_barrier.clone();
    let barrier = Arc::new(NativeProjectionBarrier {
        released: std::sync::Mutex::new(false),
        changed: std::sync::Condvar::new(),
    });
    let _release = NativeProjectionBarrierRelease(barrier.clone());
    let held = barrier.clone();
    let (entered, mut barrier_entered) = tokio::sync::mpsc::unbounded_channel();
    let hold = case == "held";
    crate::session::persistence::set_next_native_projection_probe(Arc::new(move |phase| {
        if phase == "before_history_file_sync" && fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other(
                "W08 real pre-publication IO barrier failed",
            ));
        }
        if phase == "head_parent_sync" && hold {
            entered.send(()).unwrap();
            held.wait();
        }
        Ok(())
    }));
    let server_a = MockInferenceServer::start().await.unwrap();
    let server_b = MockInferenceServer::start().await.unwrap();
    let mut held_a = server_a.expect_response_blocked(
        "S3-late-A",
        InferenceRequestMatcher::foreground(InferenceEndpoint::Messages),
        native_history_script(u5a_frames("end_turn", 0)),
    );
    let mut session = U5aPrimarySession::new(&server_a).await;
    session
        .lose_projection_reply
        .store(case == "lost", std::sync::atomic::Ordering::SeqCst);
    let mut b_row = entry_with_search_flag("messages-b", false);
    b_row.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    b_row.api_base_url = Some(server_b.url());
    b_row.api_key = Some("u5a-loopback".into());
    session
        .actor
        .models_manager
        .insert_test_entry("messages-b", b_row);
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("A native lookup"))
        .await;
    session
        .actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let actor_a = session.actor.clone();
    let running_a = tokio::task::spawn_local(async move {
        actor_a
            .process_conversation_turn_with_recovery(
                "S3-owning-A",
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
                &mut Default::default(),
            )
            .await
    });
    tokio::time::timeout(NATIVE_TIMEOUT, held_a.wait_blocked())
        .await
        .unwrap();
    assert!(!running_a.is_finished());
    session
        .actor
        .models_manager
        .set_current_model_id(acp::ModelId::new("messages-b"));
    let installed = session
        .actor
        .handle_set_session_model(crate::session::SessionModelSwitch {
            skip_prompt_rewrite: true,
            ..test_model_switch(xai_grok_sampler::SamplerConfig {
                model: "messages-b".into(),
                base_url: server_b.url(),
                api_key: Some("u5a-loopback".into()),
                api_backend: xai_grok_sampler::ApiBackend::Messages,
                context_window: 256_000,
                max_retries: Some(0),
                ..Default::default()
            })
        })
        .await
        .unwrap();
    assert_eq!(installed, acp::ModelId::new("messages-b"));
    assert_eq!(
        session
            .actor
            .chat_state_handle
            .get_sampling_config()
            .await
            .unwrap()
            .model,
        "messages-b"
    );
    assert!(!running_a.is_finished());
    held_a.release();
    tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
        .await
        .unwrap()
        .unwrap();
    session.release_decision.add_permits(1);
    let completed_a = tokio::time::timeout(NATIVE_TIMEOUT, running_a)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(completed_a, TurnOutcome::Completed { .. }));
    session
        .actor
        .session_turn_active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let (respond_to, flushed) = tokio::sync::oneshot::channel();
    session
        .persistence
        .tx
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    tokio::time::timeout(NATIVE_TIMEOUT, flushed)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let before = u5a_disk_parts(&session);
    assert_eq!(before.1["schema_version"], 3);
    assert!(
        !before.1["eligible_member_links"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(server_a.messages_request_count(), 1);
    assert_eq!(server_b.messages_request_count(), 0);
    server_b.enqueue_response("/v1/messages", native_history_script(vec![
            json!({"type":"message_start","message":{"id":"msg_first_b","type":"message","role":"assistant","model":"messages-b","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"first B completed"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ]));
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("first fresh B after late A"))
        .await;
    session.release_decision.add_permits(1);
    session
        .actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (respond_to, flushed) = tokio::sync::oneshot::channel();
    session
        .chat_proxy
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    tokio::time::timeout(NATIVE_TIMEOUT, flushed)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let head_before_b = std::fs::read(
        session
            .directory
            .path()
            .join("native_history/authority.json"),
    )
    .unwrap();
    let mirror_before_b =
        std::fs::read(session.directory.path().join("chat_history.jsonl")).unwrap();
    let _outer = SessionActor::a3_trace_outer(None);
    let domain_b = xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain {
            backend: xai_grok_sampling_types::ApiBackend::Messages,
            dialect: xai_grok_sampling_types::conversation::native_search_history::NativeReplayDialect::Messages,
            model: "messages-b".into(), row: "messages-b".into(), provider: "offline".into(), deployment: "loopback".into(),
            deployment_revision: "1".into(), endpoint: format!("{}/messages", server_b.url()), principal: "nonsecret-fixture".into(),
        };
    let final_request = std::rc::Rc::new(std::cell::RefCell::new(None));
    let captured = final_request.clone();
    let actor_b = session.actor.clone();
    let selected_domain = domain_b.clone();
    let missing_plan = case == "missing-plan";
    let mut running_b = tokio::task::spawn_local(async move {
        let mut prepare = |request: &mut xai_grok_sampling_types::ConversationRequest,
                           _: &xai_chat_state::RequestTransportBinding| {
            if missing_plan {
                request.native_history.as_mut().unwrap().invalidate_plan();
            }
            *captured.borrow_mut() = Some(request.clone());
            Ok(())
        };
        super::switch_projection::HISTORY_S3_TEST_DOMAIN
            .scope(
                selected_domain,
                super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                    NativeHistoryRequirement::Selected,
                    actor_b.process_conversation_turn_for_native_history_test(
                        "S3-first-owning-B",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                        &mut prepare,
                    ),
                ),
            )
            .await
    });
    if case == "held" {
        tokio::select! {
            _result = &mut running_b => panic!("first B completed before the held real compound barrier"),
            entered = barrier_entered.recv() => assert!(entered.is_some()),
        }
        assert!(!running_b.is_finished());
        assert_eq!(
            server_b.messages_request_count(),
            0,
            "no first-B HTTP while its real compound write is pending"
        );
        assert!(
            session.projection_acks.try_recv().is_err(),
            "no Applied/compound ACK before the actual barrier completes"
        );
        assert!(
            session.native_notifications.lock().unwrap().is_empty(),
            "no loaded/accounting publication before ACK"
        );
        barrier.release();
    }
    let mut first_b = tokio::time::timeout(NATIVE_TIMEOUT, running_b)
        .await
        .unwrap()
        .unwrap();
    if case == "failure" {
        assert!(
            first_b.is_err(),
            "a real pre-publication IO failure must refuse the first B"
        );
        assert_eq!(server_b.messages_request_count(), 0);
        assert!(session.projection_acks.try_recv().is_err());
        assert!(session.native_notifications.lock().unwrap().is_empty());
        assert_eq!(
            std::fs::read(
                session
                    .directory
                    .path()
                    .join("native_history/authority.json")
            )
            .unwrap(),
            head_before_b
        );
        assert_eq!(
            std::fs::read(session.directory.path().join("chat_history.jsonl")).unwrap(),
            mirror_before_b
        );
        fail_barrier.store(false, std::sync::atomic::Ordering::SeqCst);
        session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await
            .unwrap();
        assert_eq!(
            server_b.messages_request_count(),
            0,
            "reconciliation alone never authorizes a dead owner's send"
        );
        let captured = final_request.clone();
        let mut prepare = |request: &mut xai_grok_sampling_types::ConversationRequest,
                           _: &xai_chat_state::RequestTransportBinding| {
            *captured.borrow_mut() = Some(request.clone());
            Ok(())
        };
        first_b = super::switch_projection::HISTORY_S3_TEST_DOMAIN
            .scope(
                domain_b,
                super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                    NativeHistoryRequirement::Selected,
                    session
                        .actor
                        .process_conversation_turn_for_native_history_test(
                            "S3-fresh-B-after-failure",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(None),
                            &mut Default::default(),
                            &mut prepare,
                        ),
                ),
            )
            .await;
    }
    session
        .actor
        .session_turn_active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    if missing_plan {
        assert!(
            first_b.is_err(),
            "a deliberate plan-only loss must reach the intact K1 guard and refuse"
        );
        assert_eq!(server_b.messages_request_count(), 0);
        assert!(
            final_request
                .borrow()
                .as_ref()
                .unwrap()
                .native_history
                .as_ref()
                .unwrap()
                .plan()
                .is_none()
        );
    } else {
        assert_eq!(
            server_b.messages_request_count(),
            1,
            "the first fresh B must send after genuine complete ACK/reconciliation"
        );
        assert!(
            matches!(first_b, Ok(TurnOutcome::Completed { .. })),
            "positive first-B error: {:?}",
            first_b.as_ref().err()
        );
        let request = final_request.borrow().as_ref().unwrap().clone();
        let body: Value =
            serde_json::from_slice(request.encoded.as_ref().unwrap().as_bytes()).unwrap();
        assert_eq!(
            server_b.request_bodies()[0],
            body,
            "whole actual B body equals its checked final carrier"
        );
        assert!(!body.to_string().contains("srvtoolu_u5a"));
        assert!(body.to_string().contains("first fresh B after late A"));
    }
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let full = adapter
        .load_session(&session.actor.session_info)
        .await
        .unwrap();
    let light = adapter
        .load_session_without_updates(&session.actor.session_info)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&light.chat_history).unwrap()
    );
    let native = adapter
        .read_native_history(&session.actor.session_info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    native.matches_history(&full.chat_history).unwrap();
    let after = u5a_disk_parts(&session);
    assert_eq!(
        native_blob(session.directory.path(), &before.0["source"]),
        before.1
    );
    for partition in [
        "ordered_blocks",
        "responses",
        "eligible_member_links",
        "producing_bindings",
    ] {
        assert!(
            after.1[partition]
                .as_array()
                .unwrap()
                .starts_with(before.1[partition].as_array().unwrap())
        );
    }
    assert!(after.0["generation"].as_u64().unwrap() > before.0["generation"].as_u64().unwrap());
    assert_eq!(
        session.executions.load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    let builds = SessionActor::a3_take_outer_builds();
    assert_eq!(
        builds.len(),
        if case == "failure" { 2 } else { 1 },
        "one actor build per distinct fresh B, not per ACK retry"
    );
    let request = final_request.borrow().as_ref().unwrap().clone();
    let native_attachment = request.native_history.as_ref().unwrap();
    assert_eq!(
        native_attachment.context().requirement(),
        NativeHistoryRequirement::Selected
    );
    let loaded = session
        .actor
        .chat_state_handle
        .read_native_loaded_authority()
        .await
        .unwrap();
    assert!(
        loaded.definitions.is_empty()
            && loaded.names.is_empty()
            && loaded.promotion_names.is_empty()
    );
    let discovery =
        xai_grok_sampling_types::conversation::tool_search::discovery_items(&request.items);
    assert!(
        xai_grok_sampling_types::conversation::tool_search::loaded_tool_set(
            discovery.iter().map(|(_, item)| *item)
        )
        .is_empty()
    );
    assert!(
        xai_grok_sampling_types::conversation::tool_search::invocable_names(
            discovery.iter().map(|(_, item)| *item)
        )
        .is_empty()
    );
    assert!(
        request
            .raw_responses_input_replacements(
                xai_grok_sampling_types::ResponsesReplayDialect::Codex
            )
            .is_empty()
    );
    let mut acknowledgements = Vec::new();
    while let Ok(ack) = session.projection_acks.try_recv() {
        acknowledgements.push(ack);
    }
    if case == "lost" {
        assert_eq!(
            acknowledgements.len(),
            2,
            "one lost reply is reconciled once on the identical current-head transaction"
        );
        assert_eq!(acknowledgements[0], acknowledgements[1]);
        let attempts = session.projection_attempts.lock().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].authority_bytes, attempts[1].authority_bytes);
        assert_eq!(attempts[0].image_bytes, attempts[1].image_bytes);
        assert_eq!(attempts[0].metadata_bytes, attempts[1].metadata_bytes);
    }
    let notifications = session.native_notifications.lock().unwrap().clone();
    assert_eq!(
        notifications.len(),
        1,
        "one TUI-visible chunk and one ACP accounting envelope per completed projection, never per retry"
    );
    let notice = &notifications[0];
    let summary = notice["_meta"]["nativeHistoryAccounting"]["summary"]
        .as_str()
        .unwrap();
    assert_eq!(notice["update"]["sessionUpdate"], "agent_message_chunk");
    assert_eq!(notice["update"]["content"]["text"], summary);
    assert!(summary.len() <= 512 && summary.contains("aggregate="));
    assert!(
        notice["_meta"]["nativeHistoryAccounting"]["reasons"]
            .as_u64()
            .unwrap()
            <= 8
    );
    assert!(
        !server_b
            .request_bodies()
            .iter()
            .any(|body| body.to_string().contains("Native history owning_primary")),
        "accounting never enters model-visible history"
    );
    let observation = json!({"case":case,"B_requests":server_b.messages_request_count(),"bound_builds":builds.len(),
            "projection_ack_generations":acknowledgements.iter().map(|ack| ack.generation()).collect::<Vec<_>>(),
            "notifications":notifications,"final_items":request.items,"durable_items":full.chat_history,
            "loaded_definitions":loaded.definitions.len(),"resolution_names":loaded.names,"promotion_names":loaded.promotion_names,
            "source_digest_before":before.0["source"]["digest"],"generation_after":after.0["generation"]});
    println!("{}", json!({"R11f_W08":observation}));
    observation
}

pub(crate) struct NativeProjectionDiskFixture {
    pub directory: tempfile::TempDir,
    pub info: crate::session::info::Info,
    pub write: xai_chat_state::persistence::native::NativeProjectionWrite,
    session: U5aPrimarySession,
    server: MockInferenceServer,
}

impl NativeProjectionDiskFixture {
    pub(crate) fn fifo_sender(&self) -> tokio::sync::mpsc::UnboundedSender<PersistenceMsg> {
        self.session.chat_proxy.clone()
    }
    pub(crate) async fn fifo_projection_ack(
        &self,
        write: xai_chat_state::persistence::native::NativeProjectionWrite,
    ) -> Result<
        xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.session
            .capture_projection
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let (respond_to, reply) = tokio::sync::oneshot::channel();
        self.session
            .chat_proxy
            .send(PersistenceMsg::PersistNativeProjectionAndAck { write, respond_to })
            .unwrap();
        reply.await.unwrap()
    }
    pub(crate) async fn fifo_flush(&self) {
        let (respond_to, reply) = tokio::sync::oneshot::channel();
        self.session
            .chat_proxy
            .send(PersistenceMsg::FlushAndAck { respond_to })
            .unwrap();
        reply.await.unwrap().unwrap();
    }
}

pub(crate) async fn native_projection_disk_fixture() -> NativeProjectionDiskFixture {
    native_projection_disk_fixture_with(Vec::new(), Vec::new()).await
}

/// `native_projection_disk_fixture` with `prefix` in history before the source turn. Assistant
/// and tool-result items go in as model output, everything else as user messages.
pub(crate) async fn native_projection_disk_fixture_with_prefix(
    prefix: Vec<ConversationItem>,
) -> NativeProjectionDiskFixture {
    native_projection_disk_fixture_with(prefix, Vec::new()).await
}

/// `native_projection_disk_fixture_with_prefix`, plus `tail` user items pushed after the owning
/// prompt, so they end the refused projection's `before`.
pub(crate) async fn native_projection_disk_fixture_with(
    prefix: Vec<ConversationItem>,
    tail: Vec<ConversationItem>,
) -> NativeProjectionDiskFixture {
    native_projection_disk_fixture_with_owner_model(prefix, tail, "u5a").await
}

/// `native_projection_disk_fixture_with`, with the owning turn's replay domain on `owner_model`.
/// A model other than the source turn's `u5a` makes the owning projection demote the source
/// turn's native items, so the after image differs from `before`.
pub(crate) async fn native_projection_disk_fixture_with_owner_model(
    prefix: Vec<ConversationItem>,
    tail: Vec<ConversationItem>,
    owner_model: &str,
) -> NativeProjectionDiskFixture {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(u5a_frames("end_turn", 0)),
    );
    let mut session = U5aPrimarySession::new(&server).await;
    session.release_decision.add_permits(1);
    for item in prefix {
        match item {
            ConversationItem::ToolResult(_) => session.actor.chat_state_handle.push_tool_result(item),
            ConversationItem::Assistant(_) => {
                session.actor.chat_state_handle.push_assistant_response(item)
            }
            item => {
                session
                    .actor
                    .chat_state_handle
                    .push_user_messages_batch_and_ack(vec![item])
                    .await
                    .unwrap();
            }
        }
    }
    let _ = session.actor.chat_state_handle.get_conversation().await;
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("actual source for compound fixture"))
        .await;
    let outcome = session
        .actor
        .process_conversation_turn_with_recovery(
            "compound-fixture-source",
            None,
            None,
            None,
            &mut length_salvage::LengthSalvage::new(None),
            &mut Default::default(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let (respond_to, flushed) = tokio::sync::oneshot::channel();
    session
        .chat_proxy
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    tokio::time::timeout(NATIVE_TIMEOUT, flushed)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let parts = u5a_disk_parts(&session);
    assert_eq!(parts.1["schema_version"], 3);
    assert!(
        !parts.1["eligible_member_links"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    if owner_model != "u5a" {
        session
            .actor
            .models_manager
            .set_current_model_id(acp::ModelId::new(owner_model.to_string()));
        session
            .actor
            .handle_set_session_model(crate::session::SessionModelSwitch {
                skip_prompt_rewrite: true,
                ..test_model_switch(xai_grok_sampler::SamplerConfig {
                    model: owner_model.into(),
                    base_url: server.url(),
                    api_key: Some("u5a-loopback".into()),
                    api_backend: xai_grok_sampler::ApiBackend::Messages,
                    context_window: 256_000,
                    max_retries: Some(0),
                    ..Default::default()
                })
            })
            .await
            .unwrap();
    }
    session
        .capture_projection
        .store(true, std::sync::atomic::Ordering::SeqCst);
    session
        .actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("compound fixture owning projection"))
        .await;
    for item in tail {
        session
            .actor
            .chat_state_handle
            .push_user_messages_batch_and_ack(vec![item])
            .await
            .unwrap();
    }
    let domain = NativeReplayDomain {
        backend: xai_grok_sampling_types::ApiBackend::Messages,
        dialect: NativeReplayDialect::Messages,
        model: owner_model.into(),
        row: owner_model.into(),
        provider: "offline".into(),
        deployment: "loopback".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", server.url()),
        principal: "nonsecret-fixture".into(),
    };
    let actor = session.actor.clone();
    let run = tokio::task::spawn_local(async move {
        super::switch_projection::HISTORY_S3_TEST_DOMAIN
            .scope(
                domain,
                super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                    NativeHistoryRequirement::Selected,
                    actor.process_conversation_turn_with_recovery(
                        "compound-fixture-owner",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    ),
                ),
            )
            .await
    });
    let write = tokio::time::timeout(NATIVE_TIMEOUT, session.projection_writes.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        tokio::time::timeout(NATIVE_TIMEOUT, run)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(
        server.messages_request_count(),
        1,
        "capturing an unacknowledged candidate must not send"
    );
    write.validate().unwrap();
    let info = session.actor.session_info.clone();
    let directory = std::mem::replace(&mut session.directory, tempfile::tempdir().unwrap());
    NativeProjectionDiskFixture {
        directory,
        info,
        write,
        session,
        server,
    }
}

impl NativeProjectionDiskFixture {
    pub(crate) async fn later_native_checkpoint(
        &mut self,
    ) -> xai_chat_state::persistence::native::NativeWrite {
        self.session
            .capture_projection
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await
            .unwrap();
        self.session
            .capture_checkpoint
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.session.release_decision.add_permits(1);
        self.server.enqueue_response(
            "/v1/messages",
            native_history_script(u5a_frames("end_turn", 0)),
        );
        self.session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(
                "later source checkpoint after compound migration",
            ))
            .await;
        let actor = self.session.actor.clone();
        let running = tokio::task::spawn_local(async move {
            actor
                .process_conversation_turn_with_recovery(
                    "later-compound-source",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                    &mut Default::default(),
                )
                .await
        });
        let write = tokio::time::timeout(NATIVE_TIMEOUT, self.session.checkpoint_writes.recv())
            .await
            .unwrap()
            .unwrap();
        running.abort();
        let _ = running.await;
        write
    }
}

impl NativeProjectionDiskFixture {
    pub(crate) async fn append_ordinary(&self, text: &str) {
        self.session
            .capture_projection
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await
            .unwrap();
        self.session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(text))
            .await;
        let (respond_to, flushed) = tokio::sync::oneshot::channel();
        self.session
            .chat_proxy
            .send(PersistenceMsg::FlushAndAck { respond_to })
            .unwrap();
        tokio::time::timeout(NATIVE_TIMEOUT, flushed)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

impl NativeProjectionDiskFixture {
    pub(crate) async fn next_projection(
        &mut self,
    ) -> xai_chat_state::persistence::native::NativeProjectionWrite {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        self.session
            .capture_projection
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await
            .unwrap();
        self.session
            .capture_projection
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.session
            .actor
            .session_turn_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let domain = NativeReplayDomain {
            backend: xai_grok_sampling_types::ApiBackend::Messages,
            dialect: NativeReplayDialect::Messages,
            model: "u5a".into(),
            row: "u5a".into(),
            provider: "offline".into(),
            deployment: "loopback".into(),
            deployment_revision: "1".into(),
            endpoint: format!("{}/messages", self.server.url()),
            principal: "nonsecret-fixture".into(),
        };
        let actor = self.session.actor.clone();
        let running = tokio::task::spawn_local(async move {
            super::switch_projection::HISTORY_S3_TEST_DOMAIN
                .scope(
                    domain,
                    super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                        NativeHistoryRequirement::Selected,
                        actor.process_conversation_turn_with_recovery(
                            "metadata-only-compound-fixture",
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(None),
                            &mut Default::default(),
                        ),
                    ),
                )
                .await
        });
        let write = tokio::time::timeout(NATIVE_TIMEOUT, self.session.projection_writes.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(NATIVE_TIMEOUT, running)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        write
    }
}

pub(crate) async fn native_fullcount_encoder_checkpoint()
-> xai_chat_state::persistence::native::NativeCheckpoint {
    native_counted_encoder_checkpoint(1024).await
}

pub(crate) async fn native_counted_encoder_checkpoint(
    response_count: u64,
) -> xai_chat_state::persistence::native::NativeCheckpoint {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    assert!(response_count > 0 && response_count <= 1024 && response_count.is_multiple_of(2));
    let server = MockInferenceServer::start().await.unwrap();
    let session = U5aPrimarySession::new(&server).await;
    session
        .actor
        .agent
        .borrow()
        .tool_bridge()
        .register_mcp_tools(
            "gamma__scan".into(),
            U5aClientTool {
                name: "gamma__scan",
                kind: xai_grok_tools::types::tool::ToolKind::Other,
                executions: session.executions.clone(),
            },
            Some(json!({"type":"object","properties":{},"additionalProperties":false})),
        )
        .unwrap();
    let (prepared, _) = session.actor.prepare_native_tool_candidates_timed().await;
    let bundle = session.actor.prepared_tool_bundle(&prepared);
    let inputs = bundle
        .native_inputs
        .clone()
        .expect("the sole typed producer captures all three current schemas");
    let mut checkpoint = None;
    for generation in 0..2u64 {
        let request = format!("00000000-0000-4000-8000-{:012}", generation + 1);
        let lineage = "00000000-0000-7000-8000-000000000000";
        let probe = NativeCaptureLease::issue(
            lineage.into(),
            request.clone(),
            generation + 1,
            generation + 1,
            NATIVE_SOURCE_BYTES,
        );
        let (available, _, _) = xai_chat_state::persistence::native::NativeCheckpoint::capture_allocation_with_identity(checkpoint.as_ref(), &probe, &[], Some(inputs.as_ref())).unwrap();
        let lease = NativeCaptureLease::issue(
            lineage.into(),
            request,
            generation + 1,
            generation + 1,
            available,
        );
        let mut attempts = Vec::new();
        for ordinal in generation * (response_count / 2)..(generation + 1) * (response_count / 2) {
            let mut raw = Vec::new();
            for group in 0..2u64 {
                raw.push(json!({"type":"text","text":"ordinary source"}));
                raw.push(json!({"type":"server_tool_use","id":format!("srvtoolu_full_{ordinal}_{group}"),"name":"tool_search_tool_regex","input":{}}));
                raw.push(json!({"type":"tool_search_tool_result","tool_use_id":format!("srvtoolu_full_{ordinal}_{group}"),"content":{"type":"tool_search_tool_search_result","tool_references":[
                    {"type":"tool_reference","tool_name":"alpha__lookup"}, {"type":"tool_reference","tool_name":"zeta__fetch"}, {"type":"tool_reference","tool_name":"gamma__scan"}
                ]}}));
                raw.push(json!({"type":"text","text":"ordinary suffix"}));
            }
            let blocks: Vec<_> = raw
                .into_iter()
                .enumerate()
                .map(|(index, raw)| NativeCapturedBlock {
                    wire_index: index as u32,
                    arrival_ordinal: index as u64,
                    raw: raw.to_string(),
                    partial_json: None,
                    state: NativeBlockState::ClosedFaithful,
                })
                .collect();
            let observed_bytes = blocks.iter().map(|block| block.raw.len() as u64).sum();
            assert!(observed_bytes <= NATIVE_RESPONSE_BYTES);
            assert!(blocks.len() as u64 <= NATIVE_RESPONSE_BLOCKS);
            attempts.push(Arc::new(NativeAttemptEvidence {
                attempt: ordinal + 1,
                admitted: true,
                response_started: true,
                provider_response_id: Some(json!(format!("msg_full_{ordinal}"))),
                source_stop_reason: Some("end_turn".into()),
                stream_complete: true,
                status: NativeResponseStatus::Accepted,
                blocks,
                usage: std::collections::BTreeMap::new(),
                messages_metadata: xai_grok_sampling_types::conversation::native_search_history::NativeMessagesCapture::CompatibilityUnrecorded,
                latency_ms: Some(1),
                http_dispatches: 1,
                observed_bytes,
                failed_block: None,
                view_roles: vec![None; 8],
                view_digests: Vec::new(),
            }));
        }
        assert!(
            attempts
                .iter()
                .map(|attempt| attempt.observed_bytes)
                .sum::<u64>()
                <= NATIVE_EXCHANGE_BYTES
        );
        let next = xai_chat_state::persistence::native::NativeCheckpoint::append_with_identity(
            checkpoint.as_ref(),
            &lease,
            &attempts,
            &[],
            Some(inputs.as_ref()),
        )
        .unwrap();
        assert!(lease.charged().unwrap() <= NATIVE_CONTROL_BYTES);
        println!(
            "{}",
            json!({"construction_generation":generation + 1,"lease_charged":lease.charged().unwrap(),"lease_ceiling":NATIVE_CONTROL_BYTES,
            "ledger_bytes":next.record.ledger.byte_len,"source_bytes":next.record.source.byte_len,"responses":next.source.responses.len()})
        );
        next.validate().unwrap();
        lease.finish();
        checkpoint = Some(next);
    }
    let checkpoint = checkpoint.unwrap();
    assert_eq!(
        checkpoint.source.ordered_blocks.len() as u64,
        response_count * 8
    );
    assert_eq!(checkpoint.source.responses.len() as u64, response_count);
    assert_eq!(checkpoint.ledger.groups.len() as u64, response_count * 2);
    assert_eq!(checkpoint.ledger.usage.len() as u64, response_count);
    assert_eq!(checkpoint.ledger.observations.len() as u64, response_count);
    assert_eq!(
        checkpoint.eligible_members().unwrap().len() as u64,
        response_count * 6
    );
    checkpoint.validate().unwrap();
    checkpoint
}

fn native_shared_carrier(
    request: &xai_grok_sampling_types::ConversationRequest,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeFinalCarrier {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let mut marked = request.clone();
    let mut raw = Vec::new();
    for item in &mut marked.items {
        if let ConversationItem::Discovery { item: discovery } = item {
            let ordinal = raw.len();
            raw.push(discovery.raw().clone());
            *item = ConversationItem::assistant(format!("shared-source-member-{ordinal}"));
        }
    }
    let mut body =
        serde_json::to_value(xai_grok_sampling_types::build_messages_request(&marked)).unwrap();
    for message in body["messages"].as_array_mut().unwrap() {
        for part in message["content"].as_array_mut().unwrap() {
            if let Some(ordinal) = part["text"]
                .as_str()
                .and_then(|text| text.strip_prefix("shared-source-member-"))
                .and_then(|text| text.parse::<usize>().ok())
            {
                *part = raw[ordinal].clone();
            }
        }
    }
    NativeFinalCarrier::capture(serde_json::to_vec(&body).unwrap().into()).unwrap()
}

fn native_shared_declarations(
    request: &xai_grok_sampling_types::ConversationRequest,
    context: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequestContext,
    carrier: &xai_grok_sampling_types::conversation::native_search_history::NativeFinalCarrier,
) -> Vec<xai_grok_sampling_types::conversation::native_search_history::NativeDeclarationIdentity> {
    use xai_chat_state::persistence::native::digest;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let binding: Arc<[u8]> =
        serde_json::to_vec(&json!({"request":context.capture().issued_request,
        "generation":context.capture().binding_generation,"origin":{"status":"Captured"}}))
        .unwrap()
        .into();
    let binding_ref = NativeBlobRef {
        kind: "producing_binding".into(),
        byte_len: binding.len() as u64,
        digest: digest(&binding),
    };
    let declarations: Vec<Value> = carrier
        .declarations()
        .map(|bytes| serde_json::from_slice(bytes).unwrap())
        .unwrap_or_default();
    declarations.iter().enumerate().filter_map(|(index, declaration)| {
        let schema = declaration.get("input_schema").or_else(|| declaration.get("parameters"))?;
        let name = declaration["name"].as_str().unwrap();
        let entry = request.native_eligible_inputs.as_ref().and_then(|inputs| inputs.entries().iter().find(|entry| entry.declaration().name == name));
        let (kind, namespace, child) = if let Some(entry) = entry {
            (entry.namespace_kind(), entry.qualified_namespace().to_owned(), entry.child_name().to_owned())
        } else {
            assert_eq!(name,"DeferredToolPlaceholder","only the real lowerer's generated placeholder is outside the captured producer inventory");
            (NativeNamespaceKind::GrokBuild,"grok_build".into(),name.into())
        };
        let schema_bytes: Arc<[u8]> = serde_json::to_vec(schema).unwrap().into();
        let schema_ref = NativeBlobRef { kind:"eligible_schema".into(),byte_len:schema_bytes.len() as u64,digest:digest(&schema_bytes) };
        let snapshot = NativeEligibleSnapshot { version:1,namespace_kind:kind,qualified_namespace:namespace.clone(),child_name:child.clone(),schema:schema_ref.clone(),binding:binding_ref.clone() };
        let provenance_bytes: Arc<[u8]> = serde_json::to_vec(&snapshot).unwrap().into();
        Some(NativeDeclarationIdentity { declaration_index:index as u64,child_index:None,namespace_kind:kind,
            qualified_namespace:namespace,child_name:child,declaration:declaration.clone(),schema:schema_ref,schema_bytes,
            provenance:NativeBlobRef {kind:"eligible_snapshot".into(),byte_len:provenance_bytes.len() as u64,digest:digest(&provenance_bytes)},
            provenance_bytes,binding_bytes:Some(binding.clone()) })
    }).collect()
}

fn native_checked_shared_plan(
    checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
    request: &xai_grok_sampling_types::ConversationRequest,
    context: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequestContext,
    core: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryCore,
    carrier: xai_grok_sampling_types::conversation::native_search_history::NativeFinalCarrier,
) -> Result<
    xai_grok_sampling_types::conversation::native_search_history::NativeHistoryPlan,
    xai_grok_sampling_types::conversation::native_search_history::NativePlanRefusal,
> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let identities = native_shared_declarations(request, &context, &carrier);
    let evidence =
        NativeFinalizationEvidence::checked_native_messages(request, &core, carrier.clone())
            .map_err(|error| {
                println!("HB2 diagnosis: finalization evidence {error:?}");
                error
            })?;
    NativeHistoryPlan::checked_finalized(
        context,
        NativeHistoryPlanInput {
            record: checkpoint.record.clone(),
            input_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
            ledger_bytes: checkpoint.blobs[&checkpoint.record.ledger.digest].clone(),
            lowering_request: request,
            post_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
            carrier,
            identities,
            qualification: core.accounting.qualification.clone(),
            core,
        },
        evidence,
    )?
    .send_only()
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_shared_keep_and_finalized_responses_are_bound() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    tokio::task::LocalSet::new().run_until(async {
        let (checkpoint, request, context, core) = SessionActor::native_history_shared_source_fixture().await;
        assert_eq!(core.loaded.definitions.len(),2);
        assert_eq!(core.accounting.references.len(),2);
        let carrier = native_shared_carrier(&request);
        println!("{}",json!({"HB2_header_diagnosis":true,"record_history":checkpoint.record.history_boundary,
            "capture_history":context.capture().history,"core_history":core.accounting.history,
            "items_history":xai_chat_state::persistence::native::history_boundary(&request.items).unwrap(),
            "record_generation":checkpoint.record.generation,"capture_generation":context.capture().native_generation,
            "lineage_equal":checkpoint.record.lineage == context.capture().lineage,
            "projection_revision":checkpoint.active.projection_revision,"capture_projection":context.capture().projection_revision}));
        for member in &core.decision.members {
            let link = checkpoint.ledger.accounting.iter().find(|link| link.source == member.source).unwrap();
            let view = link.view_item.map(|index| serde_json::to_value(&request.items[index as usize]).unwrap());
            println!("{}",json!({"HB2_source_view":true,"source":member.raw,"view":view}));
        }
        let plan = native_checked_shared_plan(&checkpoint,&request,context.clone(),core.clone(),carrier.clone())
            .expect("genuine source-derived native KEEP must reach shared qualification and exact carrier binding");
        assert_eq!(validate_native_history_plan(&context,Some(&plan),&carrier),Ok(NativeHistoryReady::SendOnly));
        native_shared_negative_matrix(&checkpoint,&request,&context,&core,&carrier,&plan);
        native_responses_finalization_matrix(&checkpoint,&request,&context).await;
    }).await;
}

fn native_shared_negative_matrix(
    checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
    request: &xai_grok_sampling_types::ConversationRequest,
    context: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequestContext,
    core: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryCore,
    carrier: &xai_grok_sampling_types::conversation::native_search_history::NativeFinalCarrier,
    plan: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryPlan,
) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for fault in [
        "missing",
        "extra",
        "reordered",
        "summary",
        "changed-payload",
        "changed-id",
    ] {
        let mut body: Value = serde_json::from_slice(carrier.bytes()).unwrap();
        let content = body["messages"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|message| {
                message["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|part| part["type"] == "server_tool_use")
            })
            .unwrap()["content"]
            .as_array_mut()
            .unwrap();
        let native: Vec<_> = content
            .iter()
            .enumerate()
            .filter_map(|(index, part)| {
                matches!(
                    part["type"].as_str(),
                    Some("server_tool_use" | "tool_search_tool_result")
                )
                .then_some(index)
            })
            .collect();
        match fault {
            "missing" => {
                content.remove(native[0]);
            }
            "extra" => {
                content.push(content[native[0]].clone());
            }
            "reordered" => content.swap(native[0], native[1]),
            "summary" => content[native[0]] = json!({"type":"text","text":"legacy native summary"}),
            "changed-payload" => content[native[0]]["input"]["query"] = "changed".into(),
            "changed-id" => content[native[0]]["id"] = "srvtoolu_wrong".into(),
            _ => unreachable!(),
        }
        let changed =
            NativeFinalCarrier::capture(serde_json::to_vec(&body).unwrap().into()).unwrap();
        assert!(
            NativeFinalizationEvidence::checked_native_messages(request, core, changed.clone())
                .is_err(),
            "source-derived carrier rejects {fault}"
        );
        assert_eq!(
            validate_native_history_plan(context, Some(plan), &changed),
            Err(NativePlanRefusal::FinalCarrierChanged)
        );
    }
    for fault in [
        "missing-domain",
        "wrong-domain",
        "wrong-shape",
        "missing-receipt",
        "wrong-receipt",
    ] {
        let mut qualification = core.accounting.qualification.clone();
        match fault {
            "missing-domain" => qualification[0].source = None,
            "wrong-domain" => qualification[0].target.principal.push_str("-other"),
            "wrong-shape" => {
                qualification[0].shape.keyless_server = !qualification[0].shape.keyless_server
            }
            "missing-receipt" => qualification[0].receipt = None,
            "wrong-receipt" => {
                qualification[0]
                    .receipt
                    .as_mut()
                    .unwrap()
                    .shape
                    .result_error = true
            }
            _ => unreachable!(),
        }
        let evidence =
            NativeFinalizationEvidence::checked_native_messages(request, core, carrier.clone())
                .unwrap();
        let result = NativeHistoryPlan::checked_finalized(
            context.clone(),
            NativeHistoryPlanInput {
                record: checkpoint.record.clone(),
                input_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                ledger_bytes: checkpoint.blobs[&checkpoint.record.ledger.digest].clone(),
                lowering_request: request,
                post_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                carrier: carrier.clone(),
                identities: native_shared_declarations(request, context, carrier),
                qualification,
                core: core.clone(),
            },
            evidence,
        );
        assert_eq!(
            result,
            Err(NativePlanRefusal::InvalidQualification),
            "valid native carrier reaches the qualification negative {fault}"
        );
    }
    let mut missing = request.clone();
    missing.native_eligible_inputs = None;
    let evidence =
        NativeFinalizationEvidence::checked_native_messages(request, core, carrier.clone())
            .unwrap();
    assert_eq!(
        NativeHistoryPlan::checked_finalized(
            context.clone(),
            NativeHistoryPlanInput {
                record: checkpoint.record.clone(),
                input_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                ledger_bytes: checkpoint.blobs[&checkpoint.record.ledger.digest].clone(),
                lowering_request: &missing,
                post_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                carrier: carrier.clone(),
                identities: native_shared_declarations(request, context, carrier),
                qualification: core.accounting.qualification.clone(),
                core: core.clone(),
            },
            evidence
        ),
        Err(NativePlanRefusal::InvalidDeclarations),
        "missing current identity cannot inherit KEEP from the core"
    );
    let mut forged = core.clone();
    forged
        .decision
        .members
        .iter_mut()
        .find(|member| member.raw.is_some())
        .unwrap()
        .raw
        .as_mut()
        .unwrap()["caller_authored"] = true.into();
    assert_eq!(
        NativeFinalizationEvidence::checked_native_messages(request, &forged, carrier.clone()),
        Err(NativePlanRefusal::InvalidAccounting)
    );
    assert_eq!(
        NativeHistoryPlan::checked(
            context.clone(),
            NativeHistoryPlanInput {
                record: checkpoint.record.clone(),
                input_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                ledger_bytes: checkpoint.blobs[&checkpoint.record.ledger.digest].clone(),
                lowering_request: request,
                post_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                carrier: carrier.clone(),
                identities: native_shared_declarations(request, context, carrier),
                qualification: core.accounting.qualification.clone(),
                core: core.clone(),
            }
        ),
        Err(NativePlanRefusal::KeepCarrierUnverified),
        "the legacy no-evidence refusal is retained"
    );
}

async fn native_responses_finalization_matrix(
    checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
    original: &xai_grok_sampling_types::ConversationRequest,
    captured: &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequestContext,
) {
    use async_openai::types::responses as rs;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};
    use xai_grok_sampling_types::{ApiBackend, ResponsesReplayDialect};
    let raw_compaction = json!({"type":"compaction","id":"cmp_shared","encrypted_content":"opaque-fixture","fixture_extra":"preserved"});
    for dialect in [ResponsesReplayDialect::Codex, ResponsesReplayDialect::Other] {
        for projection in [
            NativeResponsesInputProjection::Preserve,
            NativeResponsesInputProjection::Strict,
        ] {
            let mut input = original.items.clone();
            input.push(ConversationItem::Reasoning(
                rs::ReasoningItem {
                    id: Some(String::new()),
                    summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                        text: "retained summary".into(),
                    })],
                    content: Some(vec![rs::ReasoningItemContent::ReasoningText(
                        rs::ReasoningTextContent {
                            text: "retained reasoning body".into(),
                        },
                    )]),
                    encrypted_content: None,
                    status: None,
                }
                .into(),
            ));
            input.push(ConversationItem::BackendToolCall(
                xai_grok_sampling_types::BackendToolCallItem {
                    kind: xai_grok_sampling_types::BackendToolKind::CodexRawInput(
                        xai_grok_sampling_types::CodexRawInputItem {
                            id: "cmp_shared".into(),
                            raw: raw_compaction.clone(),
                            cross_provider_fallback: Some("ordinary fallback".into()),
                            mint_tag: None,
                        },
                    ),
                },
            ));
            input.push(ConversationItem::user("Responses finalization observation"));
            let admission = xai_grok_sampling_types::SearchAdmission {
                supports_search_tool: false,
                has_searchable_tools: false,
            };
            let domain = NativeReplayDomain {
                backend: ApiBackend::Responses,
                dialect: NativeReplayDialect::Responses(dialect),
                model: "hb-responses".into(),
                row: "hb-responses".into(),
                provider: "offline".into(),
                deployment: "loopback".into(),
                deployment_revision: "1".into(),
                endpoint: "http://loopback/responses".into(),
                principal: "nonsecret-fixture".into(),
            };
            let route = TargetRoute::new(ApiBackend::Responses, Boundary::AzStrict, admission);
            let authorship = checkpoint
                .source
                .ordered_blocks
                .iter()
                .map(|block| (block.coordinates.occurrence, NativeIdAuthorship::Provider))
                .collect();
            let selected: Vec<_> = checkpoint
                .source
                .ordered_blocks
                .iter()
                .map(|block| block.coordinates.clone())
                .collect();
            let history = xai_grok_sampling_types::conversation::projection::NativePureHistory {
                record: &checkpoint.record,
                source: &checkpoint.source,
                ledger: &checkpoint.ledger,
                identity: &checkpoint.identity,
                blobs: &checkpoint.blobs,
                authorship: &authorship,
            };
            let mut core = prepare_native_history_core(
                &history,
                &xai_grok_sampling_types::conversation::projection::NativeProjectionInputs {
                    messages_replay_declarations: &xai_grok_sampling_types::conversation::native_search_history::NativeMessagesReplayDeclarations::default(),
                    target_model_id: "hb-responses",
                    target: &route,
                    tools: &[],
                    current: None,
                    selected: &selected,
                    origin_domains: &Default::default(),
                    pending: &Default::default(),
                    prior_f: None,
                },
                |group| {
                    (
                        xai_grok_sampling_types::conversation::projection::DiscoveryOrigin {
                            boundary: Boundary::Vertex,
                            owner_model_id: None,
                        },
                        NativeQualification {
                            source: None,
                            target: Some(domain.clone()),
                            request: Some(domain.clone()),
                            original_admission: admission,
                            shape: NativeReplayShape {
                                family: NativeReplayFamily::MessagesServer,
                                keyless_server: group.keyless_server_fifo,
                                output_id_present: false,
                                completed: true,
                                result_error: false,
                                referenced_members: 2,
                            },
                            receipt: None,
                            intact_membership: true,
                            current_backing: false,
                            faithful_identity: false,
                        },
                    )
                },
            )
            .unwrap();
            let boundary = xai_chat_state::persistence::native::history_boundary(&input).unwrap();
            core.accounting.history = boundary.clone();
            let mut record = checkpoint.record.clone();
            record.history_boundary = boundary.clone();
            let mut capture = captured.capture().clone();
            capture.history = boundary;
            capture.target = domain;
            capture.execution = NativeHistoryExecution::Client;
            capture.original_admission = admission;
            let selected_context = NativeHistoryRequestContext::captured(
                NativeHistoryRequirement::Selected,
                capture.clone(),
                NativeHistoryWriteAuthority::SendOnly,
            );
            let mut post = input.clone();
            for member in &core.decision.members {
                if let Some(neutral) = &member.neutral {
                    let link = checkpoint
                        .ledger
                        .accounting
                        .iter()
                        .find(|link| link.source == member.source)
                        .unwrap();
                    post[link.view_item.unwrap() as usize] =
                        ConversationItem::assistant(neutral.text.clone());
                }
            }
            let mut request = xai_grok_sampling_types::ConversationRequest {
                items: post,
                model: Some("hb-responses".into()),
                search_admission: Some(admission),
                hosted_tools: vec![xai_grok_sampling_types::HostedTool::WebSearch {
                    options: None,
                }],
                max_output_tokens: Some(4096),
                ..Default::default()
            };
            request.native_history = Some(
                xai_grok_sampling_types::request_validation::NativeHistoryRequest::new(
                    NativeHistoryRequestContext::captured(
                        NativeHistoryRequirement::Inactive,
                        capture,
                        NativeHistoryWriteAuthority::SendOnly,
                    ),
                    None,
                ),
            );
            let (sent, received) = tokio::sync::oneshot::channel::<Vec<u8>>();
            let sent = Arc::new(std::sync::Mutex::new(Some(sent)));
            let app = axum::Router::new().route("/v1/responses",axum::routing::post(move |body:axum::body::Bytes| {
                let sent = sent.clone(); async move {
                    sent.lock().unwrap().take().unwrap().send(body.to_vec()).unwrap();
                    axum::Json(json!({"id":"resp_shared","object":"response","created_at":0,"model":"hb-responses","status":"completed","output":[],
                        "usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":0}}))
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            }));
            let client = xai_grok_sampler::SamplingClient::new(xai_grok_sampler::SamplerConfig {
                base_url: format!("http://{address}/v1"),
                model: "hb-responses".into(),
                model_family: Some(
                    if dialect == ResponsesReplayDialect::Codex {
                        "codex"
                    } else {
                        "openai"
                    }
                    .into(),
                ),
                api_backend: xai_grok_sampler::ApiBackend::Responses,
                api_key: Some("shared-loopback".into()),
                strict_responses_input: projection == NativeResponsesInputProjection::Strict,
                max_completion_tokens: Some(4096),
                max_retries: Some(0),
                ..Default::default()
            })
            .unwrap();
            client
                .conversation_responses(request.clone(), &mut None)
                .await
                .unwrap();
            let bytes = tokio::time::timeout(NATIVE_TIMEOUT, received)
                .await
                .unwrap()
                .unwrap();
            drop(server);
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["store"], false);
            assert_eq!(
                body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item == &raw_compaction),
                dialect == ResponsesReplayDialect::Codex
            );
            let reasoning = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["type"] == "reasoning")
                .unwrap();
            if projection == NativeResponsesInputProjection::Strict {
                assert!(reasoning.get("id").is_none() && reasoning.get("content").is_none());
            } else {
                assert!(reasoning["id"].as_str().unwrap().starts_with("xw_"));
                assert_eq!(reasoning["content"][0]["type"], "reasoning_text");
            }
            let carrier = NativeFinalCarrier::capture(bytes.into()).unwrap();
            let evidence = NativeFinalizationEvidence::checked_responses(
                &request,
                dialect,
                projection,
                carrier.clone(),
            )
            .unwrap();
            let plan = NativeHistoryPlan::checked_finalized(
                selected_context.clone(),
                NativeHistoryPlanInput {
                    record,
                    input_history_bytes: serde_json::to_vec(&input).unwrap().into(),
                    ledger_bytes: checkpoint.blobs[&checkpoint.record.ledger.digest].clone(),
                    lowering_request: &request,
                    post_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                    carrier: carrier.clone(),
                    identities: Vec::new(),
                    qualification: core.accounting.qualification.clone(),
                    core,
                },
                evidence,
            )
            .unwrap()
            .send_only()
            .unwrap();
            assert_eq!(
                validate_native_history_plan(&selected_context, Some(&plan), &carrier),
                Ok(NativeHistoryReady::SendOnly)
            );
            let mut changed = body;
            changed["input"][0]["fixture_after_proof"] = true.into();
            let changed =
                NativeFinalCarrier::capture(serde_json::to_vec(&changed).unwrap().into()).unwrap();
            assert_eq!(
                validate_native_history_plan(&selected_context, Some(&plan), &changed),
                Err(NativePlanRefusal::FinalCarrierChanged)
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_durable_and_send_boundaries_remain_distinct() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let session = &fixture.session;
            session
                .capture_projection
                .store(false, std::sync::atomic::Ordering::SeqCst);
            session
                .actor
                .chat_state_handle
                .reconcile_native_history_projection()
                .await
                .unwrap();
            let mut history = session.actor.chat_state_handle.get_conversation().await;
            history.push(ConversationItem::assistant_tool_calls(vec![
                xai_grok_sampling_types::ToolCall {
                    namespace: None,
                    id: "S3-durable-sentinel".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
            ]));
            history.push(ConversationItem::tool_result(
                "S3-durable-sentinel",
                "DURABLE_SENTINEL".repeat(1000),
            ));
            for index in 0..14 {
                history.push(ConversationItem::user(format!(
                    "later ordinary turn {index}"
                )));
            }
            session
                .actor
                .chat_state_handle
                .replace_conversation(history);
            session.actor.chat_state_handle.record_token_usage(100_000);
            let mut config = session
                .actor
                .chat_state_handle
                .get_sampling_config()
                .await
                .unwrap();
            config.supports_search_tool = false;
            config.context_window = std::num::NonZeroU64::new(1000).unwrap();
            session
                .actor
                .chat_state_handle
                .update_sampling_config(config.clone());
            session.actor.chat_state_handle.get_conversation().await;
            let (respond_to, flushed) = tokio::sync::oneshot::channel();
            session
                .chat_proxy
                .send(PersistenceMsg::FlushAndAck { respond_to })
                .unwrap();
            flushed.await.unwrap().unwrap();
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            );
            let before = adapter
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            let domain = NativeReplayDomain {
                backend: xai_grok_sampling_types::ApiBackend::Messages,
                dialect: NativeReplayDialect::Messages,
                model: config.model.clone(),
                row: config.model.clone(),
                provider: "offline".into(),
                deployment: "loopback".into(),
                deployment_revision: "1".into(),
                endpoint: format!("{}/messages", config.base_url),
                principal: "nonsecret-fixture".into(),
            };
            session
                .actor
                .session_turn_active
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let owner = session
                .actor
                .chat_state_handle
                .register_native_history_owner(
                    session.actor.session_id_string(),
                    "S3-D-S-bound".into(),
                    domain,
                    NativeProjectionOwner::OwningPrimary,
                    session.actor.session_turn_active.clone(),
                )
                .await
                .unwrap();
            let candidates = xai_chat_state::NativeToolCandidates::builtins_only(Vec::new())
                .with_history_entry(xai_chat_state::NativeHistoryEntry::captured(
                    NativeHistoryRequirement::Selected,
                    xai_chat_state::NativeHistoryEntryIntent::OwningPrimary(owner.token()),
                ))
                .unwrap();
            let (request, binding) = session
                .actor
                .chat_state_handle
                .build_request_with_binding(
                    candidates,
                    Some("request-only-reminder-input".into()),
                    false,
                    None,
                    session.actor.session_id_string(),
                    "S3-D-S-bound".into(),
                )
                .await
                .unwrap();
            let durable = session.actor.chat_state_handle.get_conversation().await;
            let preparation = request.native_bound_preparation.clone().unwrap();
            assert_eq!(
                preparation.history(),
                &xai_chat_state::persistence::native::history_boundary(&durable).unwrap()
            );
            assert_ne!(
                preparation.mapping().durable(),
                preparation.mapping().send()
            );
            assert!(
                serde_json::to_string(&durable)
                    .unwrap()
                    .contains("DURABLE_SENTINEL")
            );
            assert!(
                !serde_json::to_string(&request.items)
                    .unwrap()
                    .contains("DURABLE_SENTINEL")
            );
            assert!(
                request.items[0]
                    .text_content()
                    .contains("request-only-reminder-input")
            );
            assert!(
                !durable
                    .iter()
                    .any(|item| item.text_content().contains("request-only-reminder-input"))
            );
            let mut missing = preparation.mapping().entries().to_vec();
            missing.pop();
            assert!(
                NativeHistoryTransformMapping::checked(
                    preparation.mapping().durable().clone(),
                    preparation.mapping().send().clone(),
                    missing
                )
                .is_err()
            );
            let mut duplicate = preparation.mapping().entries().to_vec();
            duplicate[1] = duplicate[0].clone();
            assert!(
                NativeHistoryTransformMapping::checked(
                    preparation.mapping().durable().clone(),
                    preparation.mapping().send().clone(),
                    duplicate
                )
                .is_err()
            );
            let admission = request.search_admission.unwrap();
            let completion = session
                .actor
                .chat_state_handle
                .commit_native_history_projection(
                    preparation,
                    request,
                    TargetRoute::new(config.api_backend.clone(), Boundary::Vertex, admission),
                )
                .await
                .unwrap();
            let mut final_request = xai_grok_sampling_types::ConversationRequest {
                items: completion.send_after.clone(),
                model: Some(config.model.clone()),
                search_admission: Some(admission),
                max_output_tokens: Some(4096),
                ..Default::default()
            };
            final_request.user_id = None;
            let client = xai_grok_sampler::SamplingClient::new(xai_grok_sampler::SamplerConfig {
                base_url: binding.config.base_url.clone(),
                model: binding.config.model.clone(),
                api_backend: xai_grok_sampler::ApiBackend::Messages,
                api_key: Some("D-S-loopback".into()),
                ..Default::default()
            })
            .unwrap();
            let (normalized, encoded) = client
                .finalize_conversation_messages(&final_request)
                .unwrap();
            let carrier = NativeFinalCarrier::capture(encoded.as_bytes().into()).unwrap();
            let plan = NativeHistoryPlan::checked_bound(
                completion.preparation.clone(),
                completion.certificate.clone(),
                NativeHistoryPlanInput {
                    record: completion.send_record,
                    input_history_bytes: completion.send_before,
                    ledger_bytes: completion.send_ledger_bytes,
                    lowering_request: &normalized,
                    post_history_bytes: serde_json::to_vec(&normalized.items).unwrap().into(),
                    carrier: carrier.clone(),
                    identities: Vec::new(),
                    qualification: completion.core.accounting.qualification.clone(),
                    core: completion.core,
                },
            )
            .unwrap();
            assert_eq!(
                validate_native_history_plan(plan.context(), Some(&plan), &carrier),
                Ok(NativeHistoryReady::OwningPrimary)
            );
            let full = adapter.load_session(&fixture.info).await.unwrap();
            let light = adapter
                .load_session_without_updates(&fixture.info)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(&full.chat_history).unwrap(),
                serde_json::to_value(&light.chat_history).unwrap()
            );
            assert!(
                serde_json::to_string(&full.chat_history)
                    .unwrap()
                    .contains("DURABLE_SENTINEL")
            );
            assert!(
                !serde_json::to_string(&normalized.items)
                    .unwrap()
                    .contains("DURABLE_SENTINEL")
            );
            assert_eq!(
                completion.certificate.acknowledgement().after(),
                &xai_chat_state::persistence::native::history_boundary(&full.chat_history).unwrap()
            );
            let after = adapter
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            after.matches_history(&full.chat_history).unwrap();
            assert_eq!(after.source, before.source);
            assert_eq!(after.identity, before.identity);
            assert_eq!(after.ledger.usage, before.ledger.usage);
            assert_eq!(after.ledger.observations, before.ledger.observations);
            drop(owner);
            session
                .actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
}

impl SessionActor {
    pub(in crate::session::acp_session) async fn native_idle_switch_observation(
        scenario: &str,
    ) -> Value {
        use crate::session::storage::StorageAdapter;
        use async_openai::types::responses as rs;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        use xai_grok_sampling_types::conversation::projection::{
            TargetRoute, model_boundary_class, project_switch_history,
        };
        assert!(matches!(scenario, "captured" | "ordinary-only"));
        let server = MockInferenceServer::start().await.unwrap();
        let mut session = U5aPrimarySession::new(&server).await;
        if scenario == "captured" {
            server.enqueue_response(
                "/v1/messages",
                native_history_script(u5a_frames("end_turn", 0)),
            );
            session.release_decision.add_permits(1);
            session
                .actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user(
                    "native source before idle switch",
                ))
                .await;
            assert!(matches!(
                session
                    .actor
                    .process_conversation_turn_with_recovery(
                        "S3-idle-source",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default()
                    )
                    .await,
                Ok(TurnOutcome::Completed { .. })
            ));
        }
        let reasoning = ConversationItem::Reasoning(
            rs::ReasoningItem {
                id: Some("rs_foreign".into()),
                summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                    text: "foreign reasoning summary".into(),
                })],
                content: None,
                encrypted_content: Some("foreign-signature".into()),
                status: None,
            }
            .into(),
        );
        let backend =
            ConversationItem::BackendToolCall(xai_grok_sampling_types::BackendToolCallItem {
                kind: xai_grok_sampling_types::BackendToolKind::WebSearch(rs::WebSearchToolCall {
                    id: "ws_switch_foreign".into(),
                    status: rs::WebSearchCallStatus::Completed,
                    action: Some(rs::WebSearchToolCallAction::Search(
                        rs::WebSearchActionSearch {
                            query: Some("ordinary search query".into()),
                            queries: None,
                            sources: Some(Vec::new()),
                        },
                    )),
                }),
            });
        session
            .actor
            .chat_state_handle
            .push_user_messages_batch_and_ack(vec![
                reasoning,
                backend,
                ConversationItem::user("ordinary switch suffix"),
            ])
            .await;
        let (respond_to, flushed) = tokio::sync::oneshot::channel();
        session
            .chat_proxy
            .send(PersistenceMsg::FlushAndAck { respond_to })
            .unwrap();
        flushed.await.unwrap().unwrap();
        let before = session.actor.chat_state_handle.get_conversation().await;
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        );
        let source_before = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint;
        let bridge = session.actor.agent.borrow().tool_bridge().clone();
        assert!(bridge.unregister_tool_by_name("zeta__fetch"));
        bridge.register_mcp_tools("zeta__fetch".into(),U5aClientTool {name:"zeta__fetch",kind:xai_grok_tools::types::tool::ToolKind::Other,
            executions:session.executions.clone()},Some(json!({"type":"object","description":"changed current schema","properties":{},"additionalProperties":false}))).unwrap();
        let target = "claude-opus-5.5";
        let mut row = entry_with_search_flag(target, false);
        row.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
        row.api_base_url = Some(server.url());
        row.api_key = Some("idle-loopback".into());
        session.actor.models_manager.insert_test_entry(target, row);
        let mut config = xai_grok_sampler::SamplerConfig {
            model: target.into(),
            base_url: server.url(),
            api_key: Some("idle-loopback".into()),
            api_backend: xai_grok_sampler::ApiBackend::Messages,
            context_window: 256_000,
            max_retries: Some(0),
            ..Default::default()
        };
        config.extra_headers.insert(
            xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER.into(),
            "destination-pin".into(),
        );
        let admission = xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: false,
        };
        let route = TargetRoute::new(
            config.api_backend.clone(),
            model_boundary_class(target),
            admission,
        );
        let ordinary = project_switch_history(
            &before,
            target,
            route.boundary(),
            Some("destination-pin"),
            &route,
        );
        assert!(
            serde_json::to_value(&ordinary.items).unwrap()
                != serde_json::to_value(&before).unwrap(),
            "the fixture must require a real ordinary projection"
        );
        let domain = NativeReplayDomain {
            backend: config.api_backend.clone(),
            dialect: NativeReplayDialect::Messages,
            model: target.into(),
            row: target.into(),
            provider: "offline".into(),
            deployment: "loopback".into(),
            deployment_revision: "1".into(),
            endpoint: format!("{}/messages", server.url()),
            principal: "nonsecret-fixture".into(),
        };
        session
            .actor
            .session_turn_active
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let result = super::switch_projection::HISTORY_S3_TEST_DOMAIN
            .scope(
                domain,
                super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                    NativeHistoryRequirement::Selected,
                    session
                        .actor
                        .handle_set_session_model(test_model_switch(config)),
                ),
            )
            .await
            .unwrap();
        assert_eq!(result, acp::ModelId::new(target));
        if scenario == "ordinary-only" {
            println!(
                "{}",
                json!({"empty_switch_diagnosis":true,"attempts":session.projection_attempts.lock().unwrap().iter().map(|write| json!({"commit":write.commit,"metadata":serde_json::from_slice::<Value>(&write.metadata_bytes).unwrap(),"checkpoint":serde_json::from_slice::<Value>(&write.checkpoint.bytes).unwrap()})).collect::<Vec<_>>(),"head":std::fs::read_to_string(session.directory.path().join("native_history/authority.json")).ok()})
            );
        }
        let full = adapter
            .load_session(&session.actor.session_info)
            .await
            .unwrap();
        let light = adapter
            .load_session_without_updates(&session.actor.session_info)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        let native = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        native.matches_history(&full.chat_history).unwrap();
        if let Some(source) = source_before {
            assert_eq!(native.source, source.source);
            assert_eq!(native.identity, source.identity);
        } else {
            assert!(native.source.ordered_blocks.is_empty() && native.ledger.groups.is_empty());
        }
        if scenario == "ordinary-only" {
            assert_eq!(
                serde_json::to_value(&full.chat_history).unwrap(),
                serde_json::to_value(&ordinary.items).unwrap(),
                "no native groups cannot turn an ordinary change into NoMatch"
            );
        } else {
            assert!(
                !full
                    .chat_history
                    .iter()
                    .any(|item| matches!(item, ConversationItem::Discovery { .. }))
            );
            for (index, item) in ordinary.items.iter().enumerate() {
                if !matches!(item, ConversationItem::Discovery { .. }) {
                    assert_eq!(
                        serde_json::to_value(item).unwrap(),
                        serde_json::to_value(&full.chat_history[index]).unwrap(),
                        "ordinary survivor position remains exact"
                    );
                }
            }
        }
        let mut acknowledgements = Vec::new();
        while let Ok(ack) = session.projection_acks.try_recv() {
            acknowledgements.push(ack);
        }
        assert_eq!(
            acknowledgements.len(),
            1,
            "one compound operation covers ordinary and native projection"
        );
        let loaded = session
            .actor
            .chat_state_handle
            .read_native_loaded_authority()
            .await
            .unwrap();
        assert!(
            loaded.definitions.is_empty()
                && loaded.names.is_empty()
                && loaded.promotion_names.is_empty()
        );
        let request = xai_grok_sampling_types::ConversationRequest {
            items: full.chat_history.clone(),
            ..Default::default()
        };
        let discovery =
            xai_grok_sampling_types::conversation::tool_search::discovery_items(&request.items);
        assert!(
            xai_grok_sampling_types::conversation::tool_search::loaded_tool_set(
                discovery.iter().map(|(_, item)| *item)
            )
            .is_empty()
        );
        assert!(
            request
                .raw_responses_input_replacements(
                    xai_grok_sampling_types::ResponsesReplayDialect::Codex
                )
                .is_empty()
        );
        let notifications = session.native_notifications.lock().unwrap().clone();
        assert_eq!(notifications.len(), 1);
        let observation = json!({"site":"switch_store","scenario":scenario,"generation":acknowledgements[0].generation(),
            "notifications":notifications,"loaded_definitions":loaded.definitions.len(),"resolution_names":loaded.names,"promotion_names":loaded.promotion_names,
            "native_groups":native.ledger.groups.len(),"raw_replacements":0,"ordinary_items":full.chat_history});
        println!("{}", json!({"R11f_switch":observation}));
        observation
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_selected_switch_composes_ordinary_projection() {
    tokio::task::LocalSet::new()
        .run_until(async {
            SessionActor::native_idle_switch_observation("captured").await;
            SessionActor::native_idle_switch_observation("ordinary-only").await;
        })
        .await;
}

impl NativeProjectionDiskFixture {
    async fn guarded_next_turn(&self) {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        self.session
            .capture_projection
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.session
            .actor
            .chat_state_handle
            .reconcile_native_history_projection()
            .await
            .unwrap();
        let mut row = entry_with_search_flag("u5a", false);
        row.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
        row.api_base_url = Some(self.server.url());
        row.api_key = Some("u5a-loopback".into());
        self.session
            .actor
            .models_manager
            .insert_test_entry("u5a", row);
        let mut binding = self
            .session
            .actor
            .chat_state_handle
            .capture_transport_binding()
            .await
            .unwrap();
        binding.config.supports_search_tool = false;
        self.session
            .actor
            .chat_state_handle
            .install_transport_binding(binding)
            .await
            .unwrap();
        self.server.enqueue_response("/v1/messages",native_history_script(vec![
            json!({"type":"message_start","message":{"id":"msg_next_f","type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"next F turn"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":2}}),json!({"type":"message_stop"}),
        ]));
        let before = self.server.messages_request_count();
        self.session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(
                "next source-derived turn after reload",
            ))
            .await;
        self.session
            .actor
            .session_turn_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let domain = NativeReplayDomain {
            backend: xai_grok_sampling_types::ApiBackend::Messages,
            dialect: NativeReplayDialect::Messages,
            model: "u5a".into(),
            row: "u5a".into(),
            provider: "offline".into(),
            deployment: "loopback".into(),
            deployment_revision: "1".into(),
            endpoint: format!("{}/messages", self.server.url()),
            principal: "nonsecret-fixture".into(),
        };
        let outcome = super::switch_projection::HISTORY_S3_TEST_DOMAIN
            .scope(
                domain,
                super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                    NativeHistoryRequirement::Selected,
                    self.session.actor.process_conversation_turn_with_recovery(
                        "S3-next-F-after-reload",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    ),
                ),
            )
            .await
            .unwrap();
        self.session
            .actor
            .session_turn_active
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        assert_eq!(self.server.messages_request_count(), before + 1);
        let body = self.server.request_bodies().last().unwrap().to_string();
        assert!(!body.contains("srvtoolu_u5a") && body.contains("Historical search"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_output_identity_survives_author_reload_and_next_turn() {
    use crate::session::storage::StorageAdapter;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let source = fixture.write.checkpoint.source.clone();
            let identity = fixture.write.checkpoint.identity.clone();
            let result = source
                .ordered_blocks
                .iter()
                .find(|block| {
                    let raw: Value = serde_json::from_slice(
                        &fixture.write.checkpoint.blobs[&block.block.digest],
                    )
                    .unwrap();
                    raw["type"] == "tool_search_tool_result"
                })
                .unwrap();
            let raw: Value =
                serde_json::from_slice(&fixture.write.checkpoint.blobs[&result.block.digest])
                    .unwrap();
            assert!(raw.get("id").is_none());
            fixture
                .fifo_projection_ack(fixture.write.clone())
                .await
                .unwrap();
            fixture.fifo_flush().await;
            let reopened = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            );
            let full = reopened.load_session(&fixture.info).await.unwrap();
            let light = reopened
                .load_session_without_updates(&fixture.info)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(&full.chat_history).unwrap(),
                serde_json::to_value(&light.chat_history).unwrap()
            );
            let native = reopened
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            assert_eq!(native.source, source);
            assert_eq!(native.identity, identity);
            native.matches_history(&full.chat_history).unwrap();
            fixture.guarded_next_turn().await;
            fixture.fifo_flush().await;
            let after = reopened
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            assert_eq!(after.source, source);
            assert_eq!(after.identity, identity);
            assert!(
                after
                    .active
                    .dispositions
                    .values()
                    .all(|value| value == "F" || value == "strip")
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn abandoned_native_call_never_rearms_after_reload() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{
        Boundary, DiscoveryOrigin, NativeProjectionInputs, NativePureHistory, TargetRoute,
    };
    tokio::task::LocalSet::new().run_until(async {
        use xai_grok_test_support::{InferenceEndpoint,InferenceRequestMatcher};
        let server = MockInferenceServer::start().await.unwrap();
        let mut frames = native_history_frames()[..11].to_vec();frames.push(json!({"type":"ping"}));
        let mut blocked = server.expect_response_blocked("S3-abandoned-source",InferenceRequestMatcher::foreground(InferenceEndpoint::Messages),native_history_script(frames));
        let session = Arc::new(NativeHistorySession::new(&server).await);let running = session.clone();
        let collector = tokio::task::spawn_local(async move {running.sample_outcome().await});
        tokio::time::timeout(NATIVE_TIMEOUT,blocked.wait_blocked()).await.unwrap();
        loop {
            let notified = session.observed_changed.notified();
            if session.observed.lock().unwrap().iter().any(|event| matches!(event,xai_grok_sampler::SamplingEvent::MessagesToolSearchDisplay {..})) {break;}
            tokio::time::timeout(NATIVE_TIMEOUT,notified).await.unwrap();
        }
        session.actor.cancel_active_sampling_requests();collector.abort();let _ = collector.await;
        loop {
            let notified = session.native_end_processed.notified();
            if session.native_ended.load(std::sync::atomic::Ordering::SeqCst) {break;}
            tokio::time::timeout(NATIVE_TIMEOUT,notified).await.unwrap();
        }
        blocked.release();let (respond_to,reply) = tokio::sync::oneshot::channel();session.persistence.tx.send(PersistenceMsg::FlushAndAck {respond_to}).unwrap();reply.await.unwrap().unwrap();
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(session.directory.path().to_path_buf());
        let full = adapter.load_session(&session.actor.session_info).await.unwrap();let light = adapter.load_session_without_updates(&session.actor.session_info).await.unwrap();
        assert_eq!(serde_json::to_value(&full.chat_history).unwrap(),serde_json::to_value(&light.chat_history).unwrap());
        let checkpoint = adapter.read_native_history(&session.actor.session_info).await.unwrap().checkpoint.unwrap();
        assert!(checkpoint.active.view_links.is_empty());assert!(checkpoint.ledger.groups.iter().any(|group| group.state == "AbandonedPending"));
        let authorship = checkpoint.source.ordered_blocks.iter().map(|block| (block.coordinates.occurrence,NativeIdAuthorship::Provider)).collect();
        let selected:Vec<_> = checkpoint.source.ordered_blocks.iter().map(|block| block.coordinates.clone()).collect();
        let admission = xai_grok_sampling_types::SearchAdmission {supports_search_tool:false,has_searchable_tools:false};
        let route = TargetRoute::new(xai_grok_sampling_types::ApiBackend::Messages,Boundary::Vertex,admission);
        let domain = NativeReplayDomain {backend:xai_grok_sampling_types::ApiBackend::Messages,dialect:NativeReplayDialect::Messages,
            model:"test".into(),row:"test".into(),provider:"offline".into(),deployment:"loopback".into(),deployment_revision:"1".into(),endpoint:server.url(),principal:"nonsecret-fixture".into()};
        let history = NativePureHistory {record:&checkpoint.record,source:&checkpoint.source,ledger:&checkpoint.ledger,identity:&checkpoint.identity,blobs:&checkpoint.blobs,authorship:&authorship};
        let core = prepare_native_history_core(&history,&NativeProjectionInputs {
            messages_replay_declarations: &xai_grok_sampling_types::conversation::native_search_history::NativeMessagesReplayDeclarations::default(),target_model_id:"test",target:&route,tools:&[],current:None,selected:&selected,
            origin_domains:&Default::default(),pending:&Default::default(),prior_f:None},|group| (DiscoveryOrigin {boundary:Boundary::Vertex,owner_model_id:None},NativeQualification {
                source:None,target:Some(domain.clone()),request:Some(domain.clone()),original_admission:admission,
                shape:NativeReplayShape {family:NativeReplayFamily::MessagesServer,keyless_server:group.keyless_server_fifo,output_id_present:false,
                    completed:false,result_error:false,referenced_members:0},receipt:None,intact_membership:true,current_backing:false,faithful_identity:false,
            })).unwrap_err();
        assert_eq!(core.reason, NativeUnavailable::Incomplete, "sealed cancelled prefix remains source evidence, never accepted replay");
        assert!(core.rediscovery && core.summary.len() <= 512);
        let mut config = session.actor.chat_state_handle.get_sampling_config().await.unwrap();
        config.supports_search_tool = false;
        session.actor.chat_state_handle.update_sampling_config(config);
        session.actor.chat_state_handle.get_conversation().await;
        session.actor.session_turn_active.store(true,std::sync::atomic::Ordering::SeqCst);
        let owner = session.actor.chat_state_handle.register_native_history_owner(session.actor.session_id_string(),"S3-abandoned-bound".into(),domain,
            NativeProjectionOwner::OwningPrimary,session.actor.session_turn_active.clone()).await.unwrap();
        let candidates = xai_chat_state::NativeToolCandidates::builtins_only(Vec::new()).with_history_entry(xai_chat_state::NativeHistoryEntry::captured(
            NativeHistoryRequirement::Selected,xai_chat_state::NativeHistoryEntryIntent::OwningPrimary(owner.token()))).unwrap();
        let (request,_) = session.actor.chat_state_handle.build_request_with_binding(candidates,None,false,None,session.actor.session_id_string(),"S3-abandoned-bound".into()).await.unwrap();
        let result = session.actor.chat_state_handle.commit_native_history_projection(request.native_bound_preparation.clone().unwrap(),request,route).await;
        let completion = result.expect("owner-bound commit_native_history_projection returns Ok: abandoned + terminal + Fresh is OmitSendOnly");
        assert!(
            completion.core.decision.groups.iter().any(|group| {
                group.action
                    == xai_grok_sampling_types::conversation::projection::NativeHistoryAction::OmitSendOnly
            }),
            "prepared plan group action is OmitSendOnly, actions={:?}",
            completion
                .core
                .decision
                .groups
                .iter()
                .map(|group| group.action)
                .collect::<Vec<_>>()
        );
        drop(owner);session.actor.session_turn_active.store(false,std::sync::atomic::Ordering::SeqCst);
        assert_eq!(server.messages_request_count(),1,"reopening abandoned source never dispatches it again");
        let reloaded = adapter.read_native_history(&session.actor.session_info).await.unwrap().checkpoint.unwrap();
        assert!(
            reloaded.ledger.groups.iter().any(|group| group.state == "AbandonedPending"),
            "reloaded checkpoint keeps the group AbandonedPending, never rearms it"
        );
        assert!(
            reloaded.ledger.groups.iter().all(|group| group.state != "LivePending"),
            "reload does not create a LivePending group: {:?}",
            reloaded.ledger.groups.iter().map(|group| group.state.as_str()).collect::<Vec<_>>()
        );
        assert!(
            reloaded
                .ledger
                .lifecycle
                .waiting_clients
                .iter()
                .all(|client| client.delivery != "Waiting"),
            "no ledger.lifecycle.waiting_clients entry is delivery Waiting"
        );
        assert_eq!(
            reloaded.ledger.lifecycle.terminal,
            checkpoint.ledger.lifecycle.terminal,
            "the terminal marker for the abandoned request and attempt is unchanged"
        );
        assert_eq!(
            reloaded.record.generation,
            checkpoint.record.generation + 1,
            "the owner-bound commit writes the next generation"
        );
    }).await;
}
#[tokio::test(flavor = "current_thread")]
async fn owning_primary_tool_bearing_plan_derives_declaration_identities() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};
    tokio::task::LocalSet::new().run_until(async {
        let domain = |endpoint: String| NativeReplayDomain {
            backend: xai_grok_sampling_types::ApiBackend::Messages,
            dialect: NativeReplayDialect::Messages,
            model: "u5a".into(), row: "u5a".into(), provider: "offline".into(),
            deployment: "loopback".into(), deployment_revision: "1".into(),
            endpoint, principal: "nonsecret-fixture".into(),
        };
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(u5a_frames("end_turn", 0)));
        let real_session = U5aPrimarySession::new(&server).await;
        real_session.release_decision.add_permits(1);
        real_session.actor.chat_state_handle.push_user_message_and_ack(
            ConversationItem::user("capture the tool-bearing source before Selected")
        ).await;
        real_session.actor.process_conversation_turn_with_recovery(
            "S3F-F1-source", None, None, None,
            &mut length_salvage::LengthSalvage::new(None), &mut Default::default()
        ).await.unwrap();
        assert_eq!(server.messages_request_count(), 1);
        let source_bodies = server.request_bodies();
        assert!(source_bodies[0]["tools"].as_array().unwrap().iter()
            .any(|tool| tool.get("input_schema").is_some()), "F1 real source is tool-bearing");
        server.enqueue_response("/v1/messages", native_history_script(vec![
            json!({"type":"message_start","message":{"id":"msg_s3f_f1","type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"F1 continuation"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ]));
        real_session.actor.chat_state_handle.push_user_message_and_ack(
            ConversationItem::user("send the tool-bearing Selected request")
        ).await;
        real_session.actor.session_turn_active.store(true, std::sync::atomic::Ordering::SeqCst);
        let real = super::switch_projection::HISTORY_S3_TEST_DOMAIN.scope(
            domain(format!("{}/messages", server.url())),
            super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                NativeHistoryRequirement::Selected,
                real_session.actor.process_conversation_turn_with_recovery(
                    "S3F-F1-selected", None, None, None,
                    &mut length_salvage::LengthSalvage::new(None), &mut Default::default()
                )
            )
        ).await;
        real_session.actor.session_turn_active.store(false, std::sync::atomic::Ordering::SeqCst);
        if server.messages_request_count() > 1 {
            let bodies = server.request_bodies();
            let tools = bodies.last().unwrap()["tools"].as_array().unwrap();
            assert!(tools.iter().any(|tool| tool.get("input_schema").is_some()),
                "F1 Selected send is non-vacuously tool-bearing");
            for name in ["alpha__lookup", "zeta__fetch"] {
                assert!(tools.iter().any(|tool| tool["name"] == name && tool["defer_loading"] == true),
                    "F1 Selected sends each deferred MCP declaration");
            }
        }
        eprintln!("{}", json!({"S3F_F1_leg":"real-turn","request_count":server.messages_request_count(),
            "refusal":real.as_ref().err().map(|error| error.message.to_string())}));

        let fixture = native_projection_disk_fixture().await;
        let session = &fixture.session;
        session.capture_projection.store(false, std::sync::atomic::Ordering::SeqCst);
        session.actor.chat_state_handle.reconcile_native_history_projection().await.unwrap();
        let config = session.actor.chat_state_handle.get_sampling_config().await.unwrap();
        assert!(config.supports_search_tool, "F1 replay keeps native search on");
        session.actor.session_turn_active.store(true, std::sync::atomic::Ordering::SeqCst);
        let owner = session.actor.chat_state_handle.register_native_history_owner(
            session.actor.session_id_string(), "S3F-F1-replay".into(),
            domain(format!("{}/messages", config.base_url)), NativeProjectionOwner::OwningPrimary,
            session.actor.session_turn_active.clone()
        ).await.unwrap();
        let (prepared, _) = session.actor.prepare_native_tool_candidates_timed().await;
        let bundle = session.actor.prepared_tool_bundle(&prepared);
        let inputs = bundle.native_inputs.clone().expect("F1 replay uses the real typed inventory producer");
        assert!(!inputs.entries().is_empty());
        let candidates = xai_chat_state::NativeToolCandidates::with_mcp_membership(
            bundle.specs.clone(), prepared.mcp_specs.iter().map(|spec| spec.name.clone()).collect()
        ).with_native_inputs(Some(inputs)).with_history_entry(
            xai_chat_state::NativeHistoryEntry::captured(NativeHistoryRequirement::Selected,
                xai_chat_state::NativeHistoryEntryIntent::OwningPrimary(owner.token()))
        ).unwrap();
        let (request, binding) = session.actor.chat_state_handle.build_request_with_binding(
            candidates, Some("F1-request-local-reminder".into()), false, None,
            session.actor.session_id_string(), "S3F-F1-replay".into()
        ).await.unwrap();
        let bound_tools = request.tools.clone();
        let bound_inputs = request.native_eligible_inputs.clone();
        let admission = request.search_admission.unwrap();
        let completion = session.actor.chat_state_handle.commit_native_history_projection(
            request.native_bound_preparation.clone().unwrap(), request,
            TargetRoute::new(config.api_backend.clone(), Boundary::Vertex, admission)
        ).await.unwrap();
        let final_request = xai_grok_sampling_types::ConversationRequest {
            items: completion.send_after.clone(), model: Some(config.model.clone()),
            tools: bound_tools, native_eligible_inputs: bound_inputs,
            search_admission: Some(admission), max_output_tokens: Some(4096),
            ..Default::default()
        };
        let client = xai_grok_sampler::SamplingClient::new(xai_grok_sampler::SamplerConfig {
            base_url: binding.config.base_url.clone(), model: binding.config.model.clone(),
            api_backend: xai_grok_sampler::ApiBackend::Messages, api_key: Some("F1-loopback".into()),
            ..Default::default()
        }).unwrap();
        let (normalized, encoded) = client.finalize_conversation_messages(&final_request).unwrap();
        let carrier = NativeFinalCarrier::capture(encoded.as_bytes().into()).unwrap();
        let declarations: Vec<Value> = serde_json::from_slice(carrier.declarations().unwrap()).unwrap();
        assert!(declarations.iter().any(|tool| tool.get("input_schema").is_some()),
            "F1 replay carrier is tool-bearing");
        let current = normalized.native_eligible_inputs.as_ref().unwrap();
        assert!(current.matches_specs(&normalized.tools) && !current.entries().is_empty(),
            "F1 replay carries typed entries at the bound spec positions");
        for name in ["alpha__lookup", "zeta__fetch"] {
            assert!(current.entries().iter().any(|entry| entry.declaration().name == name));
        }
        eprintln!("{}", json!({"S3F_F1_leg":"replay","typed_source":"prepare_native_tool_candidates_timed/prepared_tool_bundle",
            "typed_names":current.entries().iter().map(|entry| &entry.declaration().name).collect::<Vec<_>>(),
            "declaration_names":declarations.iter().map(|tool| &tool["name"]).collect::<Vec<_>>()}));

        let recheck = |request: &xai_grok_sampling_types::ConversationRequest, carrier: NativeFinalCarrier| {
            NativeHistoryPlan::checked_bound(completion.preparation.clone(), completion.certificate.clone(),
                NativeHistoryPlanInput {
                    record: completion.send_record.clone(), input_history_bytes: completion.send_before.clone(),
                    ledger_bytes: completion.send_ledger_bytes.clone(), lowering_request: request,
                    post_history_bytes: serde_json::to_vec(&request.items).unwrap().into(), carrier,
                    identities: Vec::new(), qualification: completion.core.accounting.qualification.clone(),
                    core: completion.core.clone(),
                })
        };
        let positive = recheck(&normalized, carrier.clone());
        eprintln!("{}", json!({"S3F_F1_leg":"replay-result",
            "refusal":positive.as_ref().err().map(|error| format!("{error:?}"))}));
        let mut late = normalized.clone();
        late.tools.push(xai_grok_sampling_types::ToolSpec {
            name: "S3F_UNTYPED_LATE".into(), description: None,
            parameters: json!({"type":"object","properties":{}}),
            exposure: xai_grok_sampling_types::ToolExposure::default(),

            namespace: None,
        });
        late.native_eligible_inputs = Some(Arc::new(current.with_appended(&late.tools).unwrap()));
        late.invalidate_encoded();
        let (late_request, late_encoded) = client.finalize_conversation_messages(&late).unwrap();
        let late_carrier = NativeFinalCarrier::capture(late_encoded.as_bytes().into()).unwrap();
        assert_eq!(recheck(&late_request, late_carrier), Err(NativePlanRefusal::InvalidDeclarations),
            "F1 refuses a declaration appended after the typed snapshot");
        assert!(real.is_ok() && positive.is_ok(),
            "S3F F1 expected both tool-bearing owning-primary legs accepted; real={:?}; replay={:?}",
            real.as_ref().err(), positive.as_ref().err());
        assert_eq!(server.messages_request_count(), 2);
        let plan = positive.unwrap();
        assert_eq!(plan.identities().len(), declarations.iter()
            .filter(|declaration| declaration.get("input_schema").is_some()).count());
        for identity in plan.identities() {
            let binding: Value = serde_json::from_slice(identity.binding_bytes.as_ref().unwrap()).unwrap();
            assert_eq!(binding["origin"]["status"], "Unknown");
        }
        assert_eq!(validate_native_history_plan(plan.context(), Some(&plan), &carrier),
            Ok(NativeHistoryReady::OwningPrimary));
        drop(owner);
        session.actor.session_turn_active.store(false, std::sync::atomic::Ordering::SeqCst);
    }).await;
}

#[derive(Clone, Copy)]
enum S3fContinuation {
    Text,
    ResultFirst,
    NoResponse,
    /// A sent continuation gets a non-retryable 400, so the twin's turn ends without an assistant item.
    Refused,
}

struct S3fPendingHandoff {
    session: U5aPrimarySession,
    server: MockInferenceServer,
    outcome: Result<TurnOutcome, acp::Error>,
    source_after_capture:
        Option<xai_grok_sampling_types::conversation::native_search_history::NativeSource>,
}

async fn s3f_live_pending_handoff(continuation: S3fContinuation) -> S3fPendingHandoff {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let server = MockInferenceServer::start().await.unwrap();
    let mut seed = u5a_frames("end_turn", 0);
    for frame in &mut seed {
        if let Some(block) = frame.get_mut("content_block") {
            for key in ["id", "tool_use_id"] {
                if block.get(key).and_then(Value::as_str) == Some("srvtoolu_u5a") {
                    block[key] = json!("srvtoolu_s3f_seed");
                }
            }
        }
        if let Some(message) = frame.get_mut("message")
            && message.get("id").and_then(Value::as_str) == Some("msg_u5a")
        {
            message["id"] = json!("msg_s3f_seed");
        }
    }
    server.enqueue_response("/v1/messages", native_history_script(seed));
    let mut frames = u5a_frames("tool_use", 1);
    frames.retain(|frame| frame.get("index").and_then(Value::as_u64) != Some(1));
    for frame in &mut frames {
        if let Some(index) = frame.get("index").and_then(Value::as_u64)
            && index > 1
        {
            frame["index"] = json!(index - 1);
        }
    }
    server.enqueue_response("/v1/messages", native_history_script(frames));
    match continuation {
        S3fContinuation::Text => {
            server.enqueue_response("/v1/messages", native_history_script(vec![
                json!({"type":"message_start","message":{"id":"msg_s3f_continuation","type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"S3F continuation complete"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ]));
        }
        S3fContinuation::ResultFirst => {
            let result = u5a_frames("tool_use", 1)
                .into_iter()
                .find(|frame| frame["type"] == "content_block_start" && frame["index"] == 1)
                .unwrap()["content_block"]
                .clone();
            server.enqueue_response("/v1/messages", native_history_script(vec![
                json!({"type":"message_start","message":{"id":"msg_s3l_continuation","type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":result}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"S3L continuation complete"}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ]));
        }
        S3fContinuation::NoResponse => {}
        S3fContinuation::Refused => {
            server.enqueue_response(
                "/v1/messages",
                ScriptedResponse::json(
                    400,
                    json!({
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": "S3F twin continuation refused by the loopback fixture"
                        }
                    }),
                ),
            );
        }
    }
    let mut session = U5aPrimarySession::new(&server).await;
    {
        let mut mcp = session.actor.mcp_state.lock().await;
        mcp.finish_init();
        mcp.complete_init();
    }
    session
        .actor
        .workspace_ops
        .bind_local_session(
            &session.actor.session_id_string(),
            session.actor.tool_context.cwd.as_path().to_path_buf(),
            session.actor.tool_context.hunk_tracker_handle.clone(),
            session.actor.agent.borrow().tool_bridge().toolset(),
            None,
        )
        .unwrap();
    session
        .capture_projection
        .store(false, std::sync::atomic::Ordering::SeqCst);
    session.release_decision.add_permits(1);
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("seed one completed native search"))
        .await;
    session
        .actor
        .process_conversation_turn_with_recovery(
            "S3F-seed",
            None,
            None,
            None,
            &mut length_salvage::LengthSalvage::new(None),
            &mut Default::default(),
        )
        .await
        .unwrap();
    tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
        .await
        .unwrap()
        .expect("S3F seed has one source ACK");
    assert!(
        session.source_acks.try_recv().is_err(),
        "S3F seed drains exactly one source ACK"
    );
    assert_eq!(
        server.messages_request_count(),
        1,
        "S3F seed sends exactly once"
    );
    let seed_checkpoint = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .expect("S3F seed is durable");
    assert_eq!(
        seed_checkpoint
            .ledger
            .groups
            .iter()
            .map(|group| group.state.as_str())
            .collect::<Vec<_>>(),
        vec!["Completed"],
        "P0-LB (s) seed leaves exactly one Completed group"
    );
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user(
            "find and run the exact pending client tool",
        ))
        .await;
    session
        .actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let domain = NativeReplayDomain {
        backend: xai_grok_sampling_types::ApiBackend::Messages,
        dialect: NativeReplayDialect::Messages,
        model: "u5a".into(),
        row: "u5a".into(),
        provider: "offline".into(),
        deployment: "loopback".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", server.url()),
        principal: "nonsecret-fixture".into(),
    };
    let actor = session.actor.clone();
    let mut running = tokio::task::spawn_local(async move {
        super::switch_projection::HISTORY_S3_TEST_DOMAIN
            .scope(
                domain,
                super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                    NativeHistoryRequirement::Selected,
                    actor.process_conversation_turn_with_recovery(
                        "S3F-live-pending",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                        &mut Default::default(),
                    ),
                ),
            )
            .await
    });
    let mut early = None;
    let source_after_capture = tokio::select! {
        result = &mut running => {
            early = Some(result.unwrap());
            None
        }
        ack = session.source_acks.recv() => {
            ack.expect("S3F source ACK channel remains live");
            let checkpoint = session.actor.chat_state_handle.read_native_history()
                .await.unwrap().checkpoint.expect("S3F real source ACK is durable");
            session.release_decision.add_permits(2);
            Some(checkpoint.source.clone())
        }
        _ = tokio::time::sleep(NATIVE_TIMEOUT) => {
            running.abort();
            panic!("S3F handoff neither finished nor acknowledged its source");
        }
    };
    let outcome = if let Some(outcome) = early {
        outcome
    } else {
        tokio::time::timeout(NATIVE_TIMEOUT, running)
            .await
            .unwrap()
            .unwrap()
    };
    session
        .actor
        .session_turn_active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let (respond_to, flushed) = tokio::sync::oneshot::channel();
    session
        .chat_proxy
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    flushed.await.unwrap().unwrap();
    S3fPendingHandoff {
        session,
        server,
        outcome,
        source_after_capture,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn owning_primary_commit_accepts_live_pending_continuation() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut handoff = s3f_live_pending_handoff(S3fContinuation::Text).await;
            let session = &mut handoff.session;
            assert_eq!(
                session.executions.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "P (a) the real client executes exactly once"
            );
            let refusal = handoff.outcome.as_ref().err().map(|error| {
                error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| error.message.as_ref())
                    .to_owned()
            });
            let checkpoint = session
                .actor
                .chat_state_handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            let captured = handoff
                .source_after_capture
                .as_ref()
                .expect("P observes the real source ACK");
            let latest = checkpoint.source.producing_bindings.last().unwrap();
            let projections: Vec<_> = session
                .projection_attempts
                .lock()
                .unwrap()
                .iter()
                .filter(|write| {
                    write
                        .checkpoint
                        .source
                        .producing_bindings
                        .iter()
                        .any(|binding| binding.request == latest.request)
                })
                .cloned()
                .collect();
            eprintln!(
                "S3F-P-H {}",
                json!({"phase":"commit","refusal":refusal,
            "post_capture_projection_count":projections.len(),
            "request_count_after_seed":handoff.server.messages_request_count() - 1})
            );
            assert!(
                !refusal
                    .as_ref()
                    .is_some_and(|text| text.contains("native compound projection refused")),
                "P (b) the real compound commit must accept the live result; refusal={refusal:?}"
            );
            assert_eq!(
                projections.len(),
                1,
                "P (c) exactly one continuation projection is persisted"
            );
            let history = session.actor.chat_state_handle.get_conversation().await;
            checkpoint.matches_history(&history).unwrap();
            let result_index = history
                .iter()
                .position(|item| {
                    matches!(item,
            ConversationItem::ToolResult(result) if result.tool_call_id == "toolu_u5a_0"
                && !result.is_error && result.content.as_ref() == "offline client result")
                })
                .expect("P (c) the executed result is in durable history");
            assert!(
                checkpoint.record.history_boundary.items > result_index as u64,
                "P (c) the checkpoint covers the executed result"
            );
            assert_eq!(
                &checkpoint.source, captured,
                "P (c) projection never changes captured source"
            );
            let group_index = checkpoint
                .ledger
                .groups
                .iter()
                .position(|group| {
                    group.state == "LivePending" && group.origin_ref == latest.origin_ref
                })
                .expect("P (c) the group remains LivePending");
            let group = &checkpoint.ledger.groups[group_index];
            assert!(
                !checkpoint.active.dispositions.contains_key(&group.key),
                "P (c) pending is not a durable group transition"
            );
            let metadata: NativeProjectionMetadata =
                serde_json::from_slice(&projections[0].metadata_bytes).unwrap();
            assert!(
                metadata
                    .groups
                    .iter()
                    .all(|transition| transition.key != group_index as u32),
                "P (c) no recorded transition names the pending group"
            );
            let mut acknowledged = None;
            while let Ok(ack) = session.projection_acks.try_recv() {
                acknowledged = Some(ack);
            }
            let acknowledged = acknowledged.expect("P (c) real persistence returns a compound ACK");
            assert_eq!(acknowledged.after(), &checkpoint.record.history_boundary);
            assert_eq!(acknowledged.generation(), checkpoint.record.generation);
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                session.directory.path().to_path_buf(),
            );
            let full = adapter
                .load_session(&session.actor.session_info)
                .await
                .unwrap();
            let light = adapter
                .load_session_without_updates(&session.actor.session_info)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(&full.chat_history).unwrap(),
                serde_json::to_value(&light.chat_history).unwrap(),
                "P (d) full and light reload agree"
            );
            let reread = adapter
                .read_native_history(&session.actor.session_info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            reread.matches_history(&full.chat_history).unwrap();
            assert_eq!(
                reread.record, checkpoint.record,
                "P (d) re-reading validates the acknowledged checkpoint"
            );
            assert_eq!(reread.source, checkpoint.source);

            let twin = s3f_live_pending_handoff(S3fContinuation::Refused).await;
            let session = &twin.session;
            assert_eq!(
                session.executions.load(std::sync::atomic::Ordering::SeqCst),
                1
            );
            let before = session
                .actor
                .chat_state_handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            let latest = before.source.producing_bindings.last().unwrap();
            let history = session.actor.chat_state_handle.get_conversation().await;
            let start = history
                .iter()
                .rposition(|item| {
                    matches!(
                        item,
                        ConversationItem::Assistant(_)
                            | ConversationItem::BackendToolCall(_)
                            | ConversationItem::Reasoning(_)
                            | ConversationItem::Discovery { .. }
                    )
                })
                .map_or(0, |index| index + 1);
            assert!(
                matches!(&history[start..], [ConversationItem::ToolResult(result)]
            if result.tool_call_id == "toolu_u5a_0" && !result.is_error
                && result.content.as_ref() == "offline client result"),
                "P (e) SwitchStore twin starts with the executed result tail"
            );
            assert_eq!(
                before
                    .ledger
                    .lifecycle
                    .exchanges
                    .get(&latest.request)
                    .map(String::as_str),
                Some("LiveBound"),
                "P (e) SwitchStore twin retains the latest live exchange"
            );
            let config = session
                .actor
                .chat_state_handle
                .get_sampling_config()
                .await
                .unwrap();
            let owner = session
                .actor
                .chat_state_handle
                .register_native_history_owner(
                    session.actor.session_id_string(),
                    "S3F-switch-twin".into(),
                    NativeReplayDomain {
                        backend: config.api_backend.clone(),
                        dialect: NativeReplayDialect::Messages,
                        model: config.model.clone(),
                        row: config.model.clone(),
                        provider: "offline".into(),
                        deployment: "loopback".into(),
                        deployment_revision: "1".into(),
                        endpoint: format!("{}/messages", config.base_url),
                        principal: "nonsecret-fixture".into(),
                    },
                    NativeProjectionOwner::SwitchStore,
                    session.actor.session_turn_active.clone(),
                )
                .await
                .unwrap();
            let (prepared, _) = session.actor.prepare_native_tool_candidates_timed().await;
            let bundle = session.actor.prepared_tool_bundle(&prepared);
            let candidates = xai_chat_state::NativeToolCandidates::with_mcp_membership(
                bundle.specs.clone(),
                prepared
                    .mcp_specs
                    .iter()
                    .map(|spec| spec.name.clone())
                    .collect(),
            )
            .with_native_inputs(bundle.native_inputs.clone())
            .with_history_entry(xai_chat_state::NativeHistoryEntry::captured(
                NativeHistoryRequirement::Selected,
                xai_chat_state::NativeHistoryEntryIntent::SwitchStore(owner.token()),
            ))
            .unwrap();
            let selected = candidates.clone().select_for_row(&config);
            let admission = xai_grok_sampling_types::SearchAdmission::for_row(
                config.supports_search_tool,
                &selected,
            );
            let result = session
                .actor
                .chat_state_handle
                .project_native_switch_history(
                    candidates,
                    config.model.clone(),
                    None,
                    TargetRoute::new(config.api_backend.clone(), Boundary::Vertex, admission),
                )
                .await;
            eprintln!(
                "S3F-P-H {}",
                json!({"phase":"grant-twin", "refusal":result.as_ref().err()
            .map(|error| format!("{error:?}")),
                    "twin_requests_after_seed":twin.server.messages_request_count() - 1,
                    "twin_outcome":twin.outcome.as_ref().err().map(|error| format!("{error:?}"))})
            );
            assert!(
                matches!(result, Err(NativeUnavailable::Incomplete)),
                "P (e) SwitchStore must retain its default pending context; result={:?}",
                result.as_ref().err()
            );
            drop(owner);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn owning_primary_live_pending_plan_is_ready() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let handoff = s3f_live_pending_handoff(S3fContinuation::Text).await;
            let refusal = handoff.outcome.as_ref().err().map(|error| {
                error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| error.message.as_ref())
                    .to_owned()
            });
            let request_count_after_seed = handoff.server.messages_request_count() - 1;
            eprintln!(
                "S3F-F4-H {}",
                json!({"phase":"plan","refusal":refusal,"request_count_after_seed":request_count_after_seed})
            );
            assert!(
                handoff.outcome.is_ok(),
                "F4 H the live pending continuation must reach OwningPrimary readiness; refusal={refusal:?}"
            );
            assert_eq!(request_count_after_seed, 2, "F4 H sends one continuation after the handoff");
            let bodies = handoff.server.request_bodies();
            let messages = bodies.last().unwrap()["messages"].as_array().unwrap();
            let last = messages.last().expect("F4 H continuation retains its final user message");
            assert_eq!(last["role"], "user");
            let parts = last["content"].as_array().unwrap();
            assert!(
                matches!(parts.as_slice(), [part]
                    if part.get("type").and_then(Value::as_str) == Some("tool_result")
                        && part.get("tool_use_id").and_then(Value::as_str) == Some("toolu_u5a_0")),
                "F4 H final user message is exactly the waiting client's result, without a synthetic tail"
            );
            eprintln!(
                "S3F-F4-H {}",
                json!({"phase":"sent","final_role":last["role"],
                    "part_types":parts.iter().map(|part| &part["type"]).collect::<Vec<_>>(),
                    "tool_use_ids":parts.iter().map(|part| &part["tool_use_id"]).collect::<Vec<_>>()})
            );
        })
        .await;
}

async fn mss_u3_reader_fixture() -> (
    U5aPrimarySession,
    MockInferenceServer,
    xai_chat_state::persistence::native::NativeCheckpoint,
    xai_grok_sampling_types::ConversationRequest,
    xai_chat_state::NativeHistoryOwnerGuard,
) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        native_history_script(u5a_frames("end_turn", 0)),
    );
    let session = U5aPrimarySession::new(&server).await;
    session.release_decision.add_permits(1);
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user("mss v3 reader source"))
        .await;
    let outcome = session
        .actor
        .process_conversation_turn_with_recovery(
            "mss-v3-source",
            None,
            None,
            None,
            &mut length_salvage::LengthSalvage::new(None),
            &mut Default::default(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let (respond_to, reply) = tokio::sync::oneshot::channel();
    session
        .chat_proxy
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    tokio::time::timeout(NATIVE_TIMEOUT, reply)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let full = adapter
        .load_session(&session.actor.session_info)
        .await
        .unwrap();
    let light = adapter
        .load_session_without_updates(&session.actor.session_info)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&full.chat_history).unwrap(),
        serde_json::to_value(&light.chat_history).unwrap()
    );
    let checkpoint = adapter
        .read_native_history(&session.actor.session_info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    checkpoint.matches_history(&full.chat_history).unwrap();
    let binding = session
        .actor
        .chat_state_handle
        .capture_transport_binding()
        .await
        .unwrap();
    let domain = NativeReplayDomain {
        backend: binding.config.api_backend.clone(),
        dialect: NativeReplayDialect::Messages,
        model: binding.config.model.clone(),
        row: binding.config.model.clone(),
        provider: "offline".into(),
        deployment: "loopback".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", server.url()),
        principal: "nonsecret-fixture".into(),
    };
    session
        .actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let owner = session
        .actor
        .chat_state_handle
        .register_native_history_owner(
            session.actor.session_id_string(),
            "mss-v3-bound".into(),
            domain,
            NativeProjectionOwner::OwningPrimary,
            session.actor.session_turn_active.clone(),
        )
        .await
        .unwrap();
    let (prepared, _) = session.actor.prepare_native_tool_candidates_timed().await;
    let bundle = session.actor.prepared_tool_bundle(&prepared);
    let projection = super::BridgeDeclarationProjection::prepared(bundle, Default::default());
    let candidates = projection
        .candidates()
        .with_history_entry(xai_chat_state::NativeHistoryEntry::captured(
            NativeHistoryRequirement::Selected,
            xai_chat_state::NativeHistoryEntryIntent::OwningPrimary(owner.token()),
        ))
        .unwrap();
    let (mut request, _) = session
        .actor
        .chat_state_handle
        .build_request_with_binding(
            candidates,
            None,
            false,
            None,
            session.actor.session_id_string(),
            "mss-v3-bound".into(),
        )
        .await
        .unwrap();
    request.items = session.actor.chat_state_handle.get_conversation().await;
    checkpoint.matches_history(&request.items).unwrap();
    assert_eq!(server.messages_request_count(), 1);
    (session, server, checkpoint.as_ref().clone(), request, owner)
}

fn mss_u3_policy_core(
    checkpoint: &R10Checkpoint,
    request: &xai_grok_sampling_types::ConversationRequest,
    domain: &xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain,
) -> Result<
    xai_grok_sampling_types::conversation::native_search_history::NativeHistoryCore,
    xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRefusal,
> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{
        Boundary, DiscoveryOrigin, NativeProjectionInputs, NativePureHistory, TargetRoute,
    };
    let authorship = checkpoint
        .source
        .ordered_blocks
        .iter()
        .map(|block| (block.coordinates.occurrence, NativeIdAuthorship::Provider))
        .collect();
    let selected: Vec<_> = checkpoint
        .source
        .ordered_blocks
        .iter()
        .map(|block| block.coordinates.clone())
        .collect();
    let history = NativePureHistory {
        record: &checkpoint.record,
        source: &checkpoint.source,
        ledger: &checkpoint.ledger,
        identity: &checkpoint.identity,
        blobs: &checkpoint.blobs,
        authorship: &authorship,
    };
    let admission = request.search_admission.unwrap();
    let route = TargetRoute::new(
        xai_grok_sampling_types::ApiBackend::Messages,
        Boundary::Vertex,
        admission,
    );
    prepare_native_history_core(
        &history,
        &NativeProjectionInputs {
            messages_replay_declarations: &xai_grok_sampling_types::conversation::native_search_history::NativeMessagesReplayDeclarations::for_request(request, &route),
            target_model_id: &domain.model,
            target: &route,
            tools: &request.tools,
            current: request.native_eligible_inputs.as_deref(),
            selected: &selected,
            origin_domains: &Default::default(),
            pending: &Default::default(),
            prior_f: None,
        },
        |group| {
            let result = checkpoint
                .source
                .ordered_blocks
                .iter()
                .find(|block| block.coordinates == group.members[1])
                .unwrap();
            let raw: Value =
                serde_json::from_slice(&checkpoint.blobs[&result.block.digest]).unwrap();
            let shape = NativeReplayShape {
                family: NativeReplayFamily::MessagesServer,
                keyless_server: false,
                output_id_present: false,
                completed: true,
                result_error: false,
                referenced_members: native_candidate_references(&raw).unwrap().len() as u64,
            };
            (
                DiscoveryOrigin {
                    boundary: Boundary::Vertex,
                    owner_model_id: Some(domain.model.clone()),
                },
                NativeQualification {
                    source: Some(domain.clone()),
                    target: Some(domain.clone()),
                    request: Some(domain.clone()),
                    original_admission: admission,
                    shape: shape.clone(),
                    receipt: Some(NativeShapeReceipt {
                        target: domain.clone(),
                        shape,
                        receipt_id: "offline-shape-only".into(),
                    }),
                    intact_membership: true,
                    current_backing: true,
                    faithful_identity: true,
                },
            )
        },
    )
}

#[tokio::test(flavor = "current_thread")]
async fn mss_u3_v3_capture_passes_policy_plan_and_projection_readers() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};
    tokio::task::LocalSet::new()
        .run_until(async {
            let (session, server, checkpoint, request, owner) = mss_u3_reader_fixture().await;
            assert_eq!(
                (
                    checkpoint.record.schema_version,
                    checkpoint.record.policy_revision,
                    checkpoint.record.reader_floor,
                    checkpoint.record.limits_revision
                ),
                (3, 1, 3, 2)
            );
            let capture = request
                .native_bound_preparation
                .as_ref()
                .unwrap()
                .context()
                .unwrap()
                .capture()
                .clone();
            let core = mss_u3_policy_core(&checkpoint, &request, &capture.target)
                .expect("MSS_U3_V3_POLICY_READER");
            assert!(
                !core.decision.groups.is_empty(),
                "MSS_U3_REAL_POLICY_GROUPS"
            );
            assert!(
                core.decision
                    .groups
                    .iter()
                    .all(|group| group.action == NativeHistoryAction::Keep),
                "MSS_U3_POLICY_UNCHANGED_KEEP"
            );
            let context = NativeHistoryRequestContext::captured(
                NativeHistoryRequirement::Selected,
                capture,
                NativeHistoryWriteAuthority::SendOnly,
            );
            let carrier = native_shared_carrier(&request);
            let plan = native_checked_shared_plan(
                &checkpoint,
                &request,
                context.clone(),
                core,
                carrier.clone(),
            )
            .expect("MSS_U3_V3_PLAN_READER");
            assert_eq!(
                validate_native_history_plan(&context, Some(&plan), &carrier),
                Ok(NativeHistoryReady::SendOnly)
            );
            let route = TargetRoute::new(
                xai_grok_sampling_types::ApiBackend::Messages,
                Boundary::Vertex,
                request.search_admission.unwrap(),
            );
            let projected = checkpoint
                .prepare_projection(
                    request.native_bound_preparation.as_ref().unwrap(),
                    &request,
                    &route,
                )
                .expect("MSS_U3_V3_PROJECTION_PREPARE");
            projected
                .write
                .validate()
                .expect("MSS_U3_V3_PROJECTION_VALIDATES");
            let original: NativeLedgerV3 =
                serde_json::from_slice(&checkpoint.blobs[&checkpoint.record.ledger.digest])
                    .unwrap();
            let written: NativeLedgerV3 = serde_json::from_slice(
                &projected.write.checkpoint.blobs[&projected.write.checkpoint.record.ledger.digest],
            )
            .expect("MSS_U3_PROJECTION_LEDGER_V3");
            assert_eq!(
                written.messages_response_metadata, original.messages_response_metadata,
                "MSS_U3_PROJECTION_METADATA_UNCHANGED"
            );
            assert_eq!(server.messages_request_count(), 1);
            drop(owner);
            session
                .actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn mss_u3_v3_mixed_tuples_refuse_at_policy_and_plan_readers() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (session, server, checkpoint, request, owner) = mss_u3_reader_fixture().await;
            let capture = request
                .native_bound_preparation
                .as_ref()
                .unwrap()
                .context()
                .unwrap()
                .capture()
                .clone();
            let domain = capture.target.clone();
            let core =
                mss_u3_policy_core(&checkpoint, &request, &domain).expect("MSS_U3_GENUINE_V3_CORE");
            let context = NativeHistoryRequestContext::captured(
                NativeHistoryRequirement::Selected,
                capture,
                NativeHistoryWriteAuthority::SendOnly,
            );
            let carrier = native_shared_carrier(&request);
            for tuple in [(3, 1, 2, 1), (3, 1, 3, 1), (2, 1, 3, 2)] {
                let mut changed = checkpoint.clone();
                changed.record.schema_version = tuple.0;
                changed.record.policy_revision = tuple.1;
                changed.record.reader_floor = tuple.2;
                changed.record.limits_revision = tuple.3;
                assert_eq!(
                    mss_u3_policy_core(&changed, &request, &domain)
                        .unwrap_err()
                        .reason,
                    NativeUnavailable::UnsupportedVersion,
                    "MSS_U3_POLICY_MIXED_TUPLE_REFUSES"
                );
                let mut capture = context.capture().clone();
                capture.versions.schema = tuple.0;
                capture.versions.policy = tuple.1;
                capture.versions.reader = tuple.2;
                capture.versions.limits = tuple.3;
                let changed_context = NativeHistoryRequestContext::captured(
                    context.requirement(),
                    capture,
                    context.authority().clone(),
                );
                assert!(
                    matches!(
                        native_checked_shared_plan(
                            &changed,
                            &request,
                            changed_context,
                            core.clone(),
                            carrier.clone()
                        ),
                        Err(NativePlanRefusal::UnsupportedVersion)
                    ),
                    "MSS_U3_PLAN_MIXED_TUPLE_REFUSES"
                );
            }
            let mut stripped = checkpoint.clone();
            let NativeIdentityExtension::Revision2 {
                eligible_member_accounting,
                ..
            } = &checkpoint.identity
            else {
                unreachable!()
            };
            let bytes = serde_json::to_vec(&NativeLedgerV2::from_parts(
                checkpoint.ledger.clone(),
                eligible_member_accounting.clone(),
            ))
            .unwrap();
            stripped.record.ledger.byte_len = bytes.len() as u64;
            stripped.record.ledger.digest = xai_chat_state::persistence::native::digest(&bytes);
            stripped
                .blobs
                .insert(stripped.record.ledger.digest.clone(), bytes.into());
            assert_eq!(
                mss_u3_policy_core(&stripped, &request, &domain)
                    .unwrap_err()
                    .reason,
                NativeUnavailable::InvalidReference,
                "MSS_U3_POLICY_REQUIRES_V3_LEDGER"
            );
            assert_eq!(server.messages_request_count(), 1);
            drop(owner);
            session
                .actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
}

fn mss_u3_fixture_source_encoding(
    source: &xai_grok_sampling_types::conversation::native_search_history::NativeSource,
    identity: &xai_grok_sampling_types::conversation::native_search_history::NativeIdentityExtension,
) -> Vec<u8> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    match identity {
        NativeIdentityExtension::Revision1Unknown => serde_json::to_vec(source).unwrap(),
        NativeIdentityExtension::Revision2 {
            eligible_member_links,
            ..
        } => {
            if source.schema_version == 3 {
                serde_json::to_vec(&NativeSourceV3::from_parts(
                    source.clone(),
                    eligible_member_links.clone(),
                ))
                .unwrap()
            } else {
                serde_json::to_vec(&NativeSourceV2::from_parts(
                    source.clone(),
                    eligible_member_links.clone(),
                ))
                .unwrap()
            }
        }
    }
}

fn mss_u3_fixture_ledger_encoding(checkpoint: &R10Checkpoint) -> Vec<u8> {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    match (&checkpoint.identity, &checkpoint.messages_metadata) {
        (
            NativeIdentityExtension::Revision2 {
                eligible_member_accounting,
                ..
            },
            NativeMessagesMetadataState::Revision3 {
                messages_response_metadata,
            },
        ) => serde_json::to_vec(&NativeLedgerV3::from_parts(
            checkpoint.ledger.clone(),
            eligible_member_accounting.clone(),
            messages_response_metadata.clone(),
        ))
        .unwrap(),
        (
            NativeIdentityExtension::Revision2 {
                eligible_member_accounting,
                ..
            },
            NativeMessagesMetadataState::LegacyUnrecorded,
        ) => serde_json::to_vec(&NativeLedgerV2::from_parts(
            checkpoint.ledger.clone(),
            eligible_member_accounting.clone(),
        ))
        .unwrap(),
        (
            NativeIdentityExtension::Revision1Unknown,
            NativeMessagesMetadataState::LegacyUnrecorded,
        ) => serde_json::to_vec(&checkpoint.ledger).unwrap(),
        _ => panic!("MSS fixture profile must be coherent"),
    }
}

fn mss_u3_fixture_extra_members(checkpoint: &R10Checkpoint) -> usize {
    let wire: Value =
        serde_json::from_slice(&checkpoint.blobs[&checkpoint.record.ledger.digest]).unwrap();
    let witnesses = wire
        .get("eligible_member_accounting")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let metadata = wire
        .get("messages_response_metadata")
        .and_then(Value::as_array)
        .map_or(0, |rows| {
            rows.len()
                + rows
                    .iter()
                    .map(|row| {
                        row["capture"]["Observed"]["observations"]
                            .as_array()
                            .map_or(0, Vec::len)
                    })
                    .sum::<usize>()
        });
    witnesses + metadata
}

fn mss_u3_disk_usage_frames() -> Vec<Value> {
    let mut frames = native_history_frames();
    frames[0]["message"]["usage"]["server_tool_use"] =
        json!({"web_search_requests":1,"web_fetch_requests":2});
    let terminal = frames.len() - 2;
    frames.splice(terminal..terminal, [
        json!({"type":"message_delta","delta":{},"usage":{"output_tokens":2,"server_tool_use":{"web_search_requests":3}}}),
        json!({"type":"message_delta","delta":{},"usage":{"output_tokens":4,"server_tool_use":{"web_fetch_requests":4}}}),
    ]);
    frames
}

async fn mss_u3_wait_native_end(session: &NativeHistorySession) {
    loop {
        let notified = session.native_end_processed.notified();
        if session
            .native_ended
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            break;
        }
        tokio::time::timeout(NATIVE_TIMEOUT, notified)
            .await
            .unwrap();
    }
    r14_flush_native_session(session).await;
}

#[tokio::test(flavor = "current_thread")]
async fn mss_u3_metadata_failed_partial_disk_roundtrip() {
    tokio::task::LocalSet::new().run_until(async {
        use crate::session::storage::StorageAdapter;
        for case in ["complete", "post-admission-failed", "pre-admission-failed", "eof"] {
            let mut frames = mss_u3_disk_usage_frames();
            if case == "post-admission-failed" {
                frames.truncate(frames.len() - 2);
                frames.push(json!({"type":"message_delta","delta":{},"usage":{"server_tool_use":{"web_search_requests":999}}}));
            } else if case == "pre-admission-failed" {
                frames.truncate(1);
                frames.push(json!({"type":"message_delta","delta":{},"usage":{"server_tool_use":{"web_search_requests":999}}}));
            } else if case == "eof" { frames.truncate(frames.len() - 2); }
            let server = MockInferenceServer::start().await.unwrap();
            server.enqueue_response("/v1/messages", native_history_script(frames));
            let session = NativeHistorySession::new(&server).await;
            let outcome = r18_primary_outcome(&session, "mss-u3-disk").await;
            mss_u3_wait_native_end(&session).await;
            let live = session.actor.chat_state_handle.read_native_history().await.unwrap();
            let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
                session.directory.path().to_path_buf());
            let info = session.actor.session_info.clone();
            let reload = adapter.read_native_history(&info).await.unwrap();
            if case == "pre-admission-failed" {
                assert!(outcome.get("failed").is_some());
                assert!(live.checkpoint.is_none() && reload.checkpoint.is_none());
                continue;
            }
            let live = live.checkpoint.expect("MSS_U3_ACTUAL_ADMITTED_PARENT");
            let reload = reload.checkpoint.unwrap();
            assert_eq!(live.bytes, reload.bytes);
            let record: Value = serde_json::from_slice(&live.bytes).unwrap();
            let source = native_blob(session.directory.path(), &record["source"]);
            let ledger = native_blob(session.directory.path(), &record["ledger"]);
            assert_eq!(source["responses"].as_array().unwrap().len(), 1);
            assert_eq!(ledger["usage"].as_array().unwrap().len(), 1);
            let metadata = ledger.get("messages_response_metadata").and_then(Value::as_array)
                .expect("MSS_U3_PERSISTED_METADATA_REQUIRED");
            assert_eq!(metadata.len(), 1);
            let usage = &ledger["usage"][0];
            assert_eq!(metadata[0]["key"], json!({"request":usage["request"],"lease":usage["lease"],
                "attempt":usage["attempt"],"response_occurrence":usage["response_occurrence"],
                "continuation":usage["continuation"]}));
            assert_eq!((record["schema_version"].clone(), record["policy_revision"].clone(),
                record["reader_floor"].clone(), record["limits_revision"].clone()),
                (json!(3), json!(1), json!(3), json!(2)));
            let captured = &metadata[0]["capture"]["Observed"];
            assert!(captured.is_object());
            let finalized = &captured["finalized"]["usage"]["Value"];
            assert_eq!(finalized["server_tool_use"], json!({"web_search_requests":3,"web_fetch_requests":4}));
            if case == "complete" {
                assert!(outcome.get("completed").is_some());
                assert_eq!(captured["coverage"], "Complete");
                assert_eq!(finalized["output_tokens"], 7);
                assert_eq!(captured["observations"].as_array().unwrap().len(), 4);
            } else {
                assert!(outcome.get("failed").is_some());
                assert!(captured["coverage"].get("Partial").is_some());
                assert_eq!(finalized["output_tokens"], 4);
                assert_eq!(captured["observations"].as_array().unwrap().len(), 3);
                assert_eq!(captured["finalized"]["terminal_observation"], json!(null));
                assert!(source["responses"][0]["status"].get("PartialTerminal").is_some());
            }
            let full = adapter.load_session(&info).await.unwrap();
            let light = adapter.load_session_without_updates(&info).await.unwrap();
            assert_eq!(serde_json::to_value(&full.chat_history).unwrap(),
                serde_json::to_value(&light.chat_history).unwrap());
            reload.matches_history(&full.chat_history).unwrap();
            assert_eq!(server.messages_request_count(), 1);
        }
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn mss_u3_metadata_foreign_key_from_real_capture_refuses() {
    use xai_chat_state::persistence::native::{NativeCheckpoint, digest};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (session, server, checkpoint, request, owner) = mss_u3_reader_fixture().await;
            checkpoint.matches_history(&request.items).unwrap();
            for field in [
                "request",
                "lease",
                "attempt",
                "response_occurrence",
                "continuation",
            ] {
                let mut bad = checkpoint.clone();
                let mut ledger: Value =
                    serde_json::from_slice(&bad.blobs[&bad.record.ledger.digest]).unwrap();
                let value = &mut ledger["messages_response_metadata"][0]["key"][field];
                *value = if field == "request" {
                    json!("x".repeat(value.as_str().unwrap().len()))
                } else {
                    json!(9)
                };
                let bytes = serde_json::to_vec(&ledger).unwrap();
                assert_eq!(bytes.len() as u64, checkpoint.record.ledger.byte_len);
                bad.record.ledger.digest = digest(&bytes);
                bad.blobs
                    .insert(bad.record.ledger.digest.clone(), bytes.into());
                bad.blob_kinds
                    .insert(bad.record.ledger.digest.clone(), "ledger".into());
                bad.bytes = serde_json::to_vec(&bad.record).unwrap().into();
                assert_eq!(bad.bytes.len(), checkpoint.bytes.len());
                let decoded = NativeCheckpoint::decode(bad.bytes.to_vec(), |reference| {
                    bad.blobs
                        .get(&reference.digest)
                        .map(|bytes| bytes.to_vec())
                        .ok_or(NativeUnavailable::InvalidReference)
                });
                assert!(
                    matches!(decoded, Err(NativeUnavailable::InvalidReference)),
                    "MSS_U3_REAL_CAPTURE_METADATA_RESPONSE_KEY"
                );
            }
            assert_eq!(server.messages_request_count(), 1);
            drop(owner);
            session
                .actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
}

const MSS_U4_PROTECTED_SELECTOR: &str = "session::acp_session::native_history_policy_tests::mss_u4_protected_metadata_same_occurrence_survives_disk_and_logs";
const MSS_U4_PROTECTED_ROOT_ENV: &str = "MSS_U4_PROTECTED_ROOT";

#[derive(Clone)]
struct MssU4DiagnosticBytes(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for MssU4DiagnosticBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut output = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("MSS_U4_DIAGNOSTIC_LOCK"))?;
        if bytes.len() > 1_048_576usize.saturating_sub(output.len()) {
            return Err(std::io::Error::other("MSS_U4_DIAGNOSTIC_BOUND"));
        }
        output.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn mss_u4_protected_children() {
    use tokio::io::AsyncReadExt;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut directories = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            directories.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let root = directories.tempdir_in(std::env::temp_dir()).unwrap();
        for mode in ["ordinary", "sampling"] {
            let home = directories.tempdir_in(root.path()).unwrap();
            let scope = xai_tty_utils::ProcessScope::new();
            // PA1 modes must apply before the test binary initializes its redirected log.
            #[cfg(unix)]
            let mut command = {
                let mut command = tokio::process::Command::new("/bin/sh");
                command.args(["-c", "umask 077; exec \"$@\"", "mss-u4"]);
                command.arg(std::env::current_exe().unwrap());
                command
            };
            #[cfg(not(unix))]
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([MSS_U4_PROTECTED_SELECTOR, "--exact", "--nocapture"])
                .env_clear()
                .env("HOME", home.path())
                .env("GROK_HOME", home.path().join("grok"))
                .env("XDG_CONFIG_HOME", home.path().join("config"))
                .env("TMPDIR", root.path())
                .env(MSS_U4_PROTECTED_ROOT_ENV, root.path())
                .env("MSS_U4_PROTECTED_MODE", mode)
                .env("RUST_MIN_STACK", "67108864")
                .env(
                    "GROK_LOG_SAMPLING",
                    if mode == "sampling" { "1" } else { "0" },
                )
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .kill_on_drop(true)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            for name in ["GROK_SHELL_BUNDLE_RG_PATH", "GROK_TOOLS_BUNDLE_RG_PATH"] {
                if let Some(path) = std::env::var_os(name) {
                    command.env(name, path);
                }
            }
            let (mut child, group) = scope.spawn(command).expect("MSS_U4_CHILD_ENROLLED");
            let mut stdout = child.stdout.take().unwrap().take(1_048_577);
            let mut stderr = child.stderr.take().unwrap().take(1_048_577);
            let mut output = Vec::new();
            let mut errors = Vec::new();
            let result = tokio::time::timeout(Duration::from_secs(120), async {
                tokio::join!(
                    child.wait(),
                    stdout.read_to_end(&mut output),
                    stderr.read_to_end(&mut errors)
                )
            })
            .await;
            let (status, read_output, read_errors) = match result {
                Ok(result) => result,
                Err(_) => {
                    scope.kill_all();
                    tokio::time::timeout(Duration::from_secs(10), child.wait())
                        .await
                        .unwrap()
                        .unwrap();
                    panic!("MSS_U4_CHILD_DEADLINE");
                }
            };
            read_output.unwrap();
            read_errors.unwrap();
            let status = status.unwrap();
            drop(group);
            assert_eq!(scope.live_count(), 0, "MSS_U4_CHILD_REAPED");
            assert!(
                output.len() <= 1_048_576 && errors.len() <= 1_048_576,
                "MSS_U4_CHILD_OUTPUT_BOUND"
            );
            let output_text = String::from_utf8_lossy(&output);
            let error_text = String::from_utf8_lossy(&errors);
            assert!(
                output_text.contains("running 1 test"),
                "MSS_U4_CHILD_EXACT_SELECTION"
            );
            assert_eq!(
                output_text.matches("MSS_U4_CHILD_ASSERTIONS_BEGIN").count(),
                1,
                "MSS_U4_CHILD_ASSERTION_LIVENESS: exit={:?}; stderr={error_text}",
                status.code()
            );
            println!(
                "MSS_U4_CHILD_RECEIPT {}",
                json!({"mode":mode,"exit":status.code(),
                "stdout_sha256":xai_chat_state::persistence::native::digest(&output),
                "stderr_sha256":xai_chat_state::persistence::native::digest(&errors),
                "exact_child":true,"environment_cleared":true,"temporary_home":true})
            );
            if !status.success() && error_text.contains("MSS_U4_SAME_OCCURRENCE_DIAGNOSTIC_MASK") {
                panic!("MSS_U4_SAME_OCCURRENCE_DIAGNOSTIC_MASK");
            }
            assert!(status.success(), "MSS_U4_PROTECTED_CHILD_FAILED");
            assert_eq!(
                output_text
                    .matches("MSS_U4_CHILD_ASSERTIONS_PASSED")
                    .count(),
                1,
                "MSS_U4_CHILD_COMPLETED_ASSERTIONS"
            );
        }
    });
}

async fn mss_u4_fragmented_source(frames: Vec<Value>) -> (String, tokio::task::JoinHandle<Value>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let body = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect::<String>();
    assert!(body.len() < 1_048_576);
    let task = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(30), async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let header_end = loop {
                let mut bytes = [0u8; 4096];
                let read = socket.read(&mut bytes).await.unwrap();
                assert!(read > 0, "MSS_U4_HTTP_REQUEST_PRESENT");
                received.extend_from_slice(&bytes[..read]);
                assert!(received.len() < 2_097_152, "MSS_U4_HTTP_REQUEST_BOUND");
                if let Some(end) = received.windows(4).position(|part| part == b"\r\n\r\n") { break end + 4; }
                assert!(received.len() < 32_768, "MSS_U4_HTTP_HEADER_BOUND");
            };
            let headers = std::str::from_utf8(&received[..header_end]).unwrap();
            assert!(headers.starts_with("POST /v1/messages "), "MSS_U4_REAL_MESSAGES_ENDPOINT");
            let length = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
            }).expect("MSS_U4_HTTP_CONTENT_LENGTH");
            assert!(length < 2_097_152, "MSS_U4_HTTP_REQUEST_BOUND");
            while received.len() < header_end + length {
                let mut bytes = [0u8; 4096];
                let read = socket.read(&mut bytes).await.unwrap();
                assert!(read > 0);
                received.extend_from_slice(&bytes[..read]);
            }
            let request: Value = serde_json::from_slice(&received[header_end..header_end+length]).unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
            for fragment in body.as_bytes().chunks(3) {
                socket.write_all(format!("{:x}\r\n", fragment.len()).as_bytes()).await.unwrap();
                socket.write_all(fragment).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
            socket.shutdown().await.unwrap();
            request
        }).await.expect("MSS_U4_FRAGMENTED_SERVER_DEADLINE")
    });
    (base_url, task)
}

async fn mss_u4_bind_fragmented_actor(actor: &Arc<SessionActor>, base_url: &str, model: &str) {
    let mut entry = entry_with_search_flag(model, model == "u5a");
    entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    entry.api_base_url = Some(base_url.into());
    entry.api_key = Some("mss-u4-synthetic".into());
    actor.models_manager.insert_test_entry(model, entry);
    let mut binding = actor
        .chat_state_handle
        .capture_transport_binding()
        .await
        .unwrap();
    binding.config.base_url = base_url.into();
    binding.config.model = model.into();
    binding.config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    binding.config.max_retries = Some(0);
    binding.credentials.api_key = Some("mss-u4-synthetic".into());
    actor
        .chat_state_handle
        .install_transport_binding(binding)
        .await
        .unwrap();
    actor
        .sampler_handle
        .update_config(xai_grok_sampler::SamplerConfig {
            base_url: base_url.into(),
            model: model.into(),
            api_key: Some("mss-u4-synthetic".into()),
            api_backend: xai_grok_sampler::ApiBackend::Messages,
            max_completion_tokens: Some(4096),
            max_retries: Some(0),
            ..Default::default()
        });
}

fn mss_u4_private_access(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = std::env::var_os(MSS_U4_PROTECTED_ROOT_ENV).unwrap();
        let root_owner = std::fs::symlink_metadata(root).unwrap().uid();
        let metadata = std::fs::symlink_metadata(path).unwrap();
        assert!(!metadata.file_type().is_symlink(), "MSS_U4_PA1_NO_LINK");
        assert_eq!(metadata.uid(), root_owner, "MSS_U4_PA1_OWNER");
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            if metadata.is_dir() { 0o700 } else { 0o600 },
            "MSS_U4_PA1_PRIVATE_MODE"
        );
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                mss_u4_private_access(&entry.unwrap().path());
            }
        }
    }
}

async fn mss_u4_protected_checkpoint(
    actor: &Arc<SessionActor>,
    directory: &std::path::Path,
    frames: &[Value],
    complete: bool,
) -> (String, String) {
    use crate::session::storage::StorageAdapter;
    let live = actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .expect("MSS_U4_ACTUAL_ADMITTED_CHECKPOINT");
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        directory.to_path_buf(),
    );
    let reload = adapter
        .read_native_history(&actor.session_info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    assert!(live.bytes == reload.bytes, "MSS_U4_ACKNOWLEDGED_DISK_BYTES");
    assert!(
        live.source == reload.source && live.ledger == reload.ledger,
        "MSS_U4_ACTOR_ADAPTER_SOURCE_LEDGER"
    );
    assert!(
        live.messages_metadata == reload.messages_metadata,
        "MSS_U4_PROTECTED_METADATA_READBACK"
    );
    assert_eq!(
        (
            reload.record.schema_version,
            reload.record.policy_revision,
            reload.record.reader_floor,
            reload.record.limits_revision
        ),
        (3, 1, 3, 2)
    );
    assert_eq!(reload.source.responses.len(), 1);
    assert_eq!(reload.ledger.usage.len(), 1);
    assert!(
        serde_json::to_value(&reload.source.responses[0]).unwrap()["provider_response_id"]
            == frames[0]["message"]["id"],
        "MSS_U4_SAME_HTTP_RESPONSE_OCCURRENCE"
    );
    let entries = match &reload.messages_metadata {
        xai_grok_sampling_types::conversation::native_search_history::NativeMessagesMetadataState::Revision3 {
            messages_response_metadata,
        } => messages_response_metadata,
        xai_grok_sampling_types::conversation::native_search_history::NativeMessagesMetadataState::LegacyUnrecorded =>
            panic!("MSS_U4_REQUIRED_METADATA_LEDGER"),
    };
    let metadata = serde_json::to_value(entries).unwrap();
    let entries = metadata.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    let usage = serde_json::to_value(&reload.ledger.usage[0]).unwrap();
    assert!(
        entries[0]["key"]
            == json!({"request":usage["request"],"lease":usage["lease"],
        "attempt":usage["attempt"],"response_occurrence":usage["response_occurrence"],
        "continuation":usage["continuation"]}),
        "MSS_U4_SAME_REQUEST_LEASE_ATTEMPT_RESPONSE_KEY"
    );
    let capture = &entries[0]["capture"]["Observed"];
    let observations = capture["observations"].as_array().unwrap();
    assert_eq!(observations.len(), if complete { 3 } else { 2 });
    assert!(
        observations[0]["stop_details"] == json!({"Value":frames[0]["message"]["stop_details"]}),
        "MSS_U4_ORIGINAL_PROTECTED_START_OBSERVATION"
    );
    let terminal = frames.len() - 2;
    let expected = if complete {
        &frames[terminal]["delta"]["stop_details"]
    } else {
        &frames[0]["message"]["stop_details"]
    };
    assert!(
        capture["finalized"]["stop_details"] == json!({"Value":expected}),
        "MSS_U4_ORIGINAL_PROTECTED_TERMINAL_REPLACEMENT"
    );
    assert!(
        capture["finalized"]["usage"]["Value"]["output_tokens"]
            == json!(if complete { 7 } else { 2 })
    );
    if complete {
        assert!(capture["coverage"] == "Complete");
        assert!(
            !reload.active.view_links.is_empty(),
            "MSS_U4_CONFIRMED_ACTIVE_MAPPINGS"
        );
    } else {
        assert!(capture["coverage"].get("Partial").is_some());
        assert!(
            capture["finalized"]["terminal_observation"].is_null(),
            "MSS_U4_REJECTED_FRAME_NOT_OBSERVED"
        );
    }
    for reference in [
        &reload.record.source,
        &reload.record.active,
        &reload.record.ledger,
    ] {
        let bytes = reload
            .blobs
            .get(&reference.digest)
            .expect("MSS_U4_RELOADED_REAL_BLOB");
        assert!(
            xai_chat_state::persistence::native::digest(bytes) == reference.digest,
            "MSS_U4_REAL_BLOB_DIGEST"
        );
        assert_eq!(bytes.len() as u64, reference.byte_len);
    }
    let ledger_bytes = reload.blobs.get(&reload.record.ledger.digest).unwrap();
    assert!(
        std::str::from_utf8(ledger_bytes)
            .unwrap()
            .contains("MSS_STOP_EXTENSION_SENTINEL"),
        "MSS_U4_AUTHORIZED_ORIGINAL_METADATA_RETAINED"
    );
    let full = adapter.load_session(&actor.session_info).await.unwrap();
    let light = adapter
        .load_session_without_updates(&actor.session_info)
        .await
        .unwrap();
    assert!(
        serde_json::to_value(&full.chat_history).unwrap()
            == serde_json::to_value(&light.chat_history).unwrap(),
        "MSS_U4_FULL_LIGHT_RELOAD_EQUAL"
    );
    reload.matches_history(&full.chat_history).unwrap();
    mss_u4_private_access(directory);
    (
        reload.record.source.digest.clone(),
        reload.record.ledger.digest.clone(),
    )
}

fn mss_u4_protected_frames(case: &str, mode: &str) -> Vec<Value> {
    let mut frames = u5a_frames("end_turn", 0);
    frames[0]["message"]["id"] = json!(format!("mss-u4-{mode}-{case}"));
    frames[0]["message"]["stop_details"] = json!({"type":null,"category":"start",
        "explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL"});
    let terminal = frames.len() - 2;
    frames[terminal]["delta"]["stop_reason"] = json!("stop_sequence");
    frames[terminal]["delta"]["stop_sequence"] = json!("ordinary-end");
    frames[terminal]["delta"]["stop_details"] = json!({"type":"terminal","category":null,
        "explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL",
        "resumable":false,"fallback_has_prefill_claim":true,"opaque":{"order":[2,1],"null":null}});
    if case == "later-rejected" {
        frames[terminal]["usage"] = json!({});
    }
    frames.insert(
        terminal,
        json!({"type":"message_delta","delta":{"stop_details":null},
        "usage":{"output_tokens":2}}),
    );
    frames
}

async fn mss_u4_protected_occurrence(frames: Vec<Value>, complete: bool) -> (String, String) {
    let server = MockInferenceServer::start().await.unwrap();
    let (base_url, fragmented) = mss_u4_fragmented_source(frames.clone()).await;
    let digests = if complete {
        let mut session = U5aPrimarySession::new(&server).await;
        mss_u4_bind_fragmented_actor(&session.actor, &base_url, "u5a").await;
        session.release_decision.add_permits(1);
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user("mss-u4-protected-source"))
            .await;
        let outcome = session
            .actor
            .process_conversation_turn_with_recovery(
                "mss-u4-protected-source",
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
                &mut Default::default(),
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "MSS_U4_ORDINARY_COMPLETE"
        );
        tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
            .await
            .unwrap()
            .unwrap();
        let (respond_to, reply) = tokio::sync::oneshot::channel();
        session
            .chat_proxy
            .send(PersistenceMsg::FlushAndAck { respond_to })
            .unwrap();
        tokio::time::timeout(NATIVE_TIMEOUT, reply)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            session.executions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "MSS_U4_SERVER_CALL_IS_NOT_CLIENT_DISPATCH"
        );
        mss_u4_protected_checkpoint(&session.actor, session.directory.path(), &frames, true).await
    } else {
        let session = NativeHistorySession::new(&server).await;
        mss_u4_bind_fragmented_actor(&session.actor, &base_url, "test").await;
        session.actor.attach_non_interactive.set(true);
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user("mss-u4-protected-source"))
            .await;
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            session.actor.process_conversation_turn_with_recovery(
                "mss-u4-protected-source",
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
                &mut Default::default(),
            ),
        )
        .await
        .expect("MSS_U4_PRIMARY_DEADLINE");
        let outcome = match result {
            Err(error) => json!({"failed":error}),
            Ok(_) => Value::Null,
        };
        assert!(
            outcome.get("failed").is_some(),
            "MSS_U4_REJECTED_KNOWN_FRAME_FAILS"
        );
        mss_u3_wait_native_end(&session).await;
        assert!(session.observed.lock().unwrap().iter().any(|event| matches!(event,
            xai_grok_sampler::SamplingEvent::Failed { error, .. }
                if error.kind == xai_grok_sampler::SamplingErrorKind::Serialization && !error.is_retryable)),
            "MSS_U4_REAL_NONRETRYABLE_PARSE_FAILURE");
        mss_u4_protected_checkpoint(&session.actor, session.directory.path(), &frames, false).await
    };
    let request = tokio::time::timeout(NATIVE_TIMEOUT, fragmented)
        .await
        .unwrap()
        .unwrap();
    assert!(
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["content"]
                .to_string()
                .contains("mss-u4-protected-source")),
        "MSS_U4_REAL_SUBMITTED_REQUEST"
    );
    assert_eq!(
        server.messages_request_count(),
        0,
        "MSS_U4_NO_UNRELATED_MOCK_OCCURRENCE"
    );
    digests
}

#[test]
fn mss_u4_protected_metadata_same_occurrence_survives_disk_and_logs() {
    use tracing_subscriber::layer::SubscriberExt;
    let mode = match std::env::var("MSS_U4_PROTECTED_MODE") {
        Ok(mode) => mode,
        Err(_) => {
            mss_u4_protected_children();
            return;
        }
    };
    assert!(matches!(mode.as_str(), "ordinary" | "sampling"));
    assert_eq!(
        std::env::var_os("TMPDIR").unwrap(),
        std::env::var_os(MSS_U4_PROTECTED_ROOT_ENV).unwrap(),
        "MSS_U4_CHILD_PA1_ROOT"
    );
    mss_u4_private_access(std::path::Path::new(
        &std::env::var_os(MSS_U4_PROTECTED_ROOT_ENV).unwrap(),
    ));
    println!("MSS_U4_CHILD_ASSERTIONS_BEGIN");
    for case in ["success", "later-rejected"] {
        let output = MssU4DiagnosticBytes(Arc::new(std::sync::Mutex::new(Vec::new())));
        let writer = output.clone();
        let fmt = tracing_subscriber::fmt::layer()
            .json()
            .without_time()
            .with_ansi(false)
            .with_current_span(false)
            .with_target(false)
            .with_writer(move || writer.clone());
        let dispatch = if mode == "sampling" {
            tracing::Dispatch::new(
                tracing_subscriber::registry()
                    .with(fmt)
                    .with(xai_grok_telemetry::sampling_log::layer()),
            )
        } else {
            tracing::Dispatch::new(tracing_subscriber::registry().with(fmt))
        };
        let frames = mss_u4_protected_frames(case, &mode);
        let (source_digest, ledger_digest) = tracing::dispatcher::with_default(&dispatch, || {
            let span = tracing::info_span!(target: "sampling_log", "mss_u4_occurrence", mss_u4_case = case);
            let _entered = span.enter();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(
                tokio::task::LocalSet::new().run_until(mss_u4_protected_occurrence(
                    frames.clone(),
                    case == "success",
                )),
            )
        });
        drop(dispatch);
        let ordinary = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        let sampling = if mode == "sampling" {
            assert!(
                xai_grok_telemetry::sampling_log::flush_sampling_log_for_tests(),
                "MSS_U4_TA1_REAL_FLUSH"
            );
            let home = std::path::PathBuf::from(std::env::var("GROK_HOME").unwrap());
            let file = home.join("logs").join("sampling.jsonl");
            let metadata = std::fs::metadata(&file).expect("MSS_U4_REAL_ENABLED_SAMPLING_FILE");
            assert!(
                metadata.len() > 0 && metadata.len() <= 1_048_576,
                "MSS_U4_SAMPLING_OUTPUT_BOUND"
            );
            let text = std::fs::read_to_string(&file).unwrap();
            mss_u4_private_access(&home);
            Some(text)
        } else {
            None
        };
        for text in std::iter::once(&ordinary).chain(sampling.iter()) {
            assert!(
                !text.contains("MSS_STOP_EXTENSION_"),
                "MSS_U4_SAME_OCCURRENCE_DIAGNOSTIC_MASK"
            );
            let records: Vec<Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .filter(|record: &Value| {
                    record["spans"]
                        .as_array()
                        .is_some_and(|spans| spans.iter().any(|span| span["mss_u4_case"] == case))
                })
                .collect();
            assert!(
                records
                    .iter()
                    .any(|record| record["fields"]["event"] == "client_new"),
                "MSS_U4_AUTHENTIC_CLIENT_NEW"
            );
            let data: Vec<&str> = records
                .iter()
                .filter(|record| record["fields"]["event"] == "sse_chunk")
                .map(|record| {
                    assert!(record["level"] == "INFO" && record["fields"]["backend"] == "messages");
                    record["fields"]["data"].as_str().unwrap()
                })
                .collect();
            let mut expected_frames = frames.clone();
            expected_frames[0]["message"]["stop_details"]["fallback_credit_token"] =
                json!("[REDACTED_STOP_EXTENSION]");
            let terminal = frames.len() - 2;
            expected_frames[terminal]["delta"]["stop_details"]["fallback_credit_token"] =
                json!("[REDACTED_STOP_EXTENSION]");
            if case == "later-rejected" {
                expected_frames.pop();
            }
            let expected: Vec<String> = expected_frames.iter().map(Value::to_string).collect();
            assert!(
                data.iter().copied().eq(expected.iter().map(String::as_str)),
                "MSS_U4_WHOLE_NONSECRET_SSE_PRESERVATION"
            );
        }
        if mode == "ordinary" && case == "later-rejected" {
            let records: Vec<Value> = ordinary
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert!(
                records
                    .iter()
                    .any(|record| record["fields"]["raw_data"].is_string()
                        && record["fields"]["error"]
                            .as_str()
                            .is_some_and(|error| error.contains("output_tokens"))),
                "MSS_U4_REAL_ORDINARY_PARSE_ERROR"
            );
        }
        println!(
            "MSS_U4_CASE_PROOF {}",
            json!({"mode":mode,"case":case,"source_sha256":source_digest,
            "ledger_sha256":ledger_digest,"actor_issued_lease":true,"same_occurrence":true,
            "protected_roundtrip":true,"diagnostics_masked":true,"ordinary_preserved":true,
            "sampling_flushed":mode == "sampling","request_fragment_bytes":3})
        );
    }
    println!("MSS_U4_CHILD_ASSERTIONS_PASSED");
}

#[tokio::test(flavor = "current_thread")]
async fn split_server_result_after_results_continuation_completes_live_group() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{
        Boundary, DiscoveryOrigin, NativeHistoryAction, NativeProjectionInputs, NativePureHistory,
        TargetRoute,
    };
    tokio::task::LocalSet::new().run_until(async {
        let mut handoff = s3f_live_pending_handoff(S3fContinuation::ResultFirst).await;
        let session = &mut handoff.session;
        assert!(handoff.outcome.is_ok(), "H-1 (a) result-first continuation completes");
        assert_eq!(session.executions.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(handoff.server.messages_request_count(), 3);
        tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv()).await.unwrap()
            .expect("H-1 (b) response 2 receives a source ACK");
        assert!(session.source_acks.try_recv().is_err(), "H-1 (b) exactly one further ACK");
        let live = session.actor.chat_state_handle.read_native_history().await.unwrap()
            .checkpoint.expect("H-1 response 2 is captured");
        let captured = handoff.source_after_capture.as_ref().expect("H-1 response 1 captured");
        let r1 = captured.producing_bindings.last().unwrap();
        let position = live.source.producing_bindings.iter().position(|b| b.request == r1.request).unwrap();
        let r2 = &live.source.producing_bindings[position + 1];
        assert_eq!(live.source.producing_bindings.last(), Some(r2));
        let before = session.projection_attempts.lock().unwrap().iter()
            .find(|write| write.checkpoint.source.producing_bindings.last() == Some(r1))
            .expect("H-1 has the real response-1 compound checkpoint").checkpoint.clone();
        let result = live.source.ordered_blocks.iter().find(|block| {
            block.coordinates.producing_binding == r2.request && {
                let raw: Value = serde_json::from_slice(&live.blobs[&block.block.digest]).unwrap();
                raw["type"] == "tool_search_tool_result" && raw["tool_use_id"] == "srvtoolu_u5a"
            }
        }).expect("H-1 response 2 begins with the matching server result");
        assert_eq!(result.coordinates.block, 0);
        let history = session.actor.chat_state_handle.get_conversation().await;
        let capture_end = result.coordinates.item as usize;
        let capture_start = history[..capture_end].iter().rposition(|item| matches!(item,
            ConversationItem::Assistant(_) | ConversationItem::BackendToolCall(_)
                | ConversationItem::Reasoning(_) | ConversationItem::Discovery { .. }))
            .map_or(0, |index| index + 1);
        let tail = &history[capture_start..capture_end];
        assert!(matches!(tail, [ConversationItem::ToolResult(result)] if result.tool_call_id == "toolu_u5a_0"),
            "H-1 exact capture-time input is the executed client result");
        let mut expected = before.ledger.groups.clone();
        let group_index = expected.iter().position(|group| group.origin_ref == r1.origin_ref
            && group.validated_join.as_deref() == Some("srvtoolu_u5a")).unwrap();
        let key = expected[group_index].key.clone();
        expected[group_index].members.push(result.coordinates.clone());
        expected[group_index].state = "Completed".into();
        let expected_lifecycle = expected.iter().map(|group| (group.key.clone(), group.state.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf());
        let full = adapter.load_session(&session.actor.session_info).await.unwrap();
        let light = adapter.load_session_without_updates(&session.actor.session_info).await.unwrap();
        assert_eq!(serde_json::to_value(&full.chat_history).unwrap(), serde_json::to_value(&light.chat_history).unwrap(),
            "H-1 (d) full and light reload agree");
        let disk = adapter.read_native_history(&session.actor.session_info).await.unwrap().checkpoint.unwrap();
        assert_eq!(disk.record, live.record, "H-1 (d) disk and live records agree");
        assert_eq!(disk.source, live.source);
        disk.matches_history(&full.chat_history).unwrap();
        let selected = disk.source.ordered_blocks.iter().map(|block| block.coordinates.clone()).collect::<Vec<_>>();
        let authorship = disk.source.ordered_blocks.iter().map(|block| (block.coordinates.occurrence, NativeIdAuthorship::Provider))
            .collect::<std::collections::BTreeMap<_, _>>();
        let admission = xai_grok_sampling_types::SearchAdmission { supports_search_tool: true, has_searchable_tools: true };
        let route = TargetRoute::new(xai_grok_sampling_types::ApiBackend::Messages, Boundary::Vertex, admission);
        let domain = NativeReplayDomain { backend: xai_grok_sampling_types::ApiBackend::Messages,
            dialect: NativeReplayDialect::Messages, model: "u5a".into(), row: "u5a".into(), provider: "offline".into(),
            deployment: "loopback".into(), deployment_revision: "1".into(), endpoint: format!("{}/messages", handoff.server.url()),
            principal: "nonsecret-fixture".into() };
        let core = prepare_native_history_core(&NativePureHistory { record: &disk.record, source: &disk.source,
            ledger: &disk.ledger, identity: &disk.identity, blobs: &disk.blobs, authorship: &authorship },
            &NativeProjectionInputs {
                messages_replay_declarations: &xai_grok_sampling_types::conversation::native_search_history::NativeMessagesReplayDeclarations::default(), target_model_id: "u5a", target: &route, tools: &[], current: None,
                selected: &selected, origin_domains: &Default::default(), pending: &Default::default(), prior_f: None },
            |group| (DiscoveryOrigin { boundary: Boundary::Vertex, owner_model_id: None }, NativeQualification {
                source: None, target: Some(domain.clone()), request: Some(domain.clone()), original_admission: admission,
                shape: NativeReplayShape { family: NativeReplayFamily::MessagesServer, keyless_server: group.keyless_server_fifo,
                    output_id_present: false, completed: true, result_error: false, referenced_members: 0 },
                receipt: None, intact_membership: true, current_backing: false, faithful_identity: false }));
        let core_reason = core.as_ref().err().map(|error| error.reason);
        session.actor.chat_state_handle.push_user_message_and_ack(ConversationItem::user("one later Selected turn")).await;
        handoff.server.enqueue_response("/v1/messages", native_history_script(vec![
            json!({"type":"message_start","message":{"id":"msg_s3l_later","type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"S3L later turn complete"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ]));
        session.release_decision.add_permits(1);
        session.actor.session_turn_active.store(true, std::sync::atomic::Ordering::SeqCst);
        let later = super::switch_projection::HISTORY_S3_TEST_DOMAIN.scope(domain,
            super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(NativeHistoryRequirement::Selected,
                session.actor.process_conversation_turn_with_recovery("S3L-later", None, None, None,
                    &mut length_salvage::LengthSalvage::new(None), &mut Default::default()))).await;
        session.actor.session_turn_active.store(false, std::sync::atomic::Ordering::SeqCst);
        let refusal = later.as_ref().err().map(|error| error.data.as_ref().and_then(|data| data.get("message"))
            .and_then(Value::as_str).unwrap_or_else(|| error.message.as_ref()).to_owned());
        let (respond_to, flushed) = tokio::sync::oneshot::channel();
        session.chat_proxy.send(PersistenceMsg::FlushAndAck { respond_to }).unwrap();
        flushed.await.unwrap().unwrap();
        let after = session.actor.chat_state_handle.read_native_history().await.unwrap().checkpoint.unwrap();
        let terminal_keys = live.ledger.lifecycle.terminal.keys().filter(|name| name.starts_with(&format!("{}:", r2.request)))
            .cloned().collect::<Vec<_>>();
        assert_eq!((live.ledger.groups.clone(), core_reason, later.is_ok(), refusal, handoff.server.messages_request_count()),
            (expected.clone(), None, true, None, 4), "H-1 (c), (e), (f) capture, reloaded core, and next Selected request agree");
        assert_eq!(live.ledger.lifecycle.groups, expected_lifecycle);
        assert_eq!(live.ledger.lifecycle.exchanges.get(&r2.request).map(String::as_str), Some("Terminal"));
        assert!(terminal_keys.is_empty(), "H-1 (c) a joined result writes no terminal marker");
        assert_eq!(live.ledger.lifecycle.exchanges.get(&r1.request).map(String::as_str), Some("LiveBound"));
        assert!(live.ledger.lifecycle.waiting_clients.iter().any(|client| client.source.producing_binding == r1.request
            && client.client_id == "toolu_u5a_0" && client.delivery == "Waiting"));
        let core = core.expect("H-1 (e) the real reloaded core accepts the joined group");
        assert_eq!(core.decision.groups.len(), live.ledger.groups.len());
        let decision = core.decision.groups.iter().find(|group| group.key == key).unwrap();
        assert_eq!(decision.members, expected[group_index].members);
        assert_eq!(decision.action, NativeHistoryAction::F);
        assert_eq!(after.active.dispositions.get(&key).map(String::as_str), Some("F"));
        fn carries_server_id(value: &Value) -> bool {
            match value {
                Value::Object(fields) => fields.get("id").or_else(|| fields.get("tool_use_id"))
                    .and_then(Value::as_str) == Some("srvtoolu_u5a") || fields.values().any(carries_server_id),
                Value::Array(values) => values.iter().any(carries_server_id),
                _ => false,
            }
        }
        let bodies = handoff.server.request_bodies();
        assert!(!carries_server_id(bodies.last().unwrap()), "H-1 (f) F removes both native halves from request 4");
    }).await;
}

#[derive(Clone, Copy)]
enum Nj22eRoute {
    Selected,
    Inactive,
}

async fn nj22e_local_session(
    server: &MockInferenceServer,
) -> (NativeHistorySession, Arc<std::sync::atomic::AtomicUsize>) {
    let directory = tempfile::tempdir().unwrap();
    let config = xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_completion_tokens: Some(4096),
        max_retries: Some(0),
        ..Default::default()
    };
    let info = crate::session::info::Info {
        id: acp::SessionId::new(format!(
            "native-history-{}",
            directory.path().file_name().unwrap().to_string_lossy()
        )),
        cwd: "/tmp".into(),
    };
    let persistence = crate::session::persistence::new_with_explicit_dir(
        &info,
        directory.path().to_path_buf(),
        acp::ModelId::new("test"),
        xai_grok_sampler::SamplingClient::new(config.clone()).unwrap(),
        "test".into(),
        crate::session::persistence::ExplicitSessionOpen::New {
            identity: None,
            next_trace_turn: None,
        },
    )
    .await
    .unwrap();
    let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let native_notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let notifications = native_notifications.clone();
    let gateway_task = tokio::task::spawn_local(async move {
        while let Some(message) = gateway_rx.recv().await {
            if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                let value = serde_json::to_value(&args.request).unwrap();
                if value["_meta"]["nativeHistoryAccounting"].is_object() {
                    notifications.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let _ = args.response_tx.send(Ok(()));
            }
        }
    });
    let (mut actor, _) = create_test_actor_with_chat_persistence(
        0,
        256_000,
        85,
        gateway_tx,
        persistence.tx.clone(),
        Box::new(
            crate::session::chat_persistence::ChannelChatPersistence::new(persistence.tx.clone()),
        ),
    )
    .await;
    actor.session_info = info;
    actor.max_retries = 0;
    actor.memory.flush_config.enabled = false;
    actor.memory.dream_config.enabled = false;
    actor.memory.save_on_end = false;
    let (manager, models) = manager_with_entries();
    let mut row = entry_with_search_flag("test", true);
    row.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    row.api_base_url = Some(server.url());
    row.api_key = config.api_key.clone();
    manager.insert_test_entry("test", row);
    manager.set_current_model_id(acp::ModelId::new("test"));
    actor.models_manager = manager;
    let mut binding = actor
        .chat_state_handle
        .capture_transport_binding()
        .await
        .unwrap();
    binding.config.base_url = server.url();
    binding.config.model = "test".into();
    binding.config.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    binding.config.supports_search_tool = true;
    binding.config.max_completion_tokens = Some(4096);
    binding.config.max_retries = Some(0);
    binding.credentials.api_key = config.api_key.clone();
    binding.credentials.auth_type = xai_chat_state::AuthType::ApiKey;
    actor
        .chat_state_handle
        .install_transport_binding(binding)
        .await
        .unwrap();
    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for name in ["alpha__lookup", "zeta__fetch"] {
        actor
            .agent
            .borrow()
            .tool_bridge()
            .register_mcp_tools(
                name.into(),
                U5aClientTool {
                    name,
                    kind: xai_grok_tools::types::tool::ToolKind::Other,
                    executions: executions.clone(),
                },
                Some(json!({"type":"object","properties":{},"additionalProperties":false})),
            )
            .unwrap();
    }
    let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
    actor.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
        config,
        xai_grok_sampler::RetryPolicy {
            max_retries: 0,
            ..Default::default()
        },
        sampler_tx,
    );
    let actor = Arc::new(actor);
    let drainer = actor.clone();
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = observed.clone();
    let observed_changed = Arc::new(tokio::sync::Notify::new());
    let changed = observed_changed.clone();
    let native_end_processed = Arc::new(tokio::sync::Notify::new());
    let end_processed = native_end_processed.clone();
    let native_ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ended = native_ended.clone();
    let sampler_task = tokio::task::spawn_local(async move {
        while let Some(event) = sampler_rx.recv().await {
            let end = matches!(&event, xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                evidence: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent::End, ..
            });
            recorded.lock().unwrap().push(event.clone());
            changed.notify_one();
            drainer.handle_sampling_event(event).await;
            if end {
                ended.store(true, std::sync::atomic::Ordering::SeqCst);
                end_processed.notify_one();
            }
        }
    });
    (
        NativeHistorySession {
            actor,
            persistence,
            directory,
            tasks: vec![gateway_task, sampler_task],
            _models: models,
            observed,
            observed_changed,
            native_end_processed,
            native_ended,
        },
        native_notifications,
    )
}

fn nj22e_normalize(value: &mut Value, tokens: &[(String, &'static str)]) {
    match value {
        Value::String(text) => {
            let date = regex::Regex::new(r"(?m)(Today's date: )[^\r\n]+").unwrap();
            *text = date.replace_all(text, "${1}<local-date>").into_owned();
            for (token, placeholder) in tokens {
                if !token.is_empty() {
                    *text = text.replace(token, placeholder);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                nj22e_normalize(item, tokens);
            }
        }
        Value::Object(fields) => {
            for item in fields.values_mut() {
                nj22e_normalize(item, tokens);
            }
        }
        _ => {}
    }
}

fn nj22e_canonical(value: &Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), nj22e_canonical(value)))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(nj22e_canonical).collect()),
        _ => value.clone(),
    }
}

async fn nj22e_structured_output_disk(route: Nj22eRoute) {
    use crate::session::storage::StorageAdapter;
    use sha2::{Digest, Sha256};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let server = MockInferenceServer::start().await.unwrap();
    let (session, notifications) = nj22e_local_session(&server).await;
    let initial = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap();
    assert!(
        initial
            .checkpoint
            .as_ref()
            .is_none_or(|checkpoint| checkpoint.source.ordered_blocks.is_empty()),
        "NJ22E starts without a retained KEEP obligation"
    );
    if matches!(route, Nj22eRoute::Selected) {
        let mut frames = native_history_frames();
        frames[0]["message"]["id"] = json!("msg_nj22e_source_setup");
        server.enqueue_response("/v1/messages", native_history_script(frames));
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(
                "capture an unqualified source before the Selected schema turn",
            ))
            .await;
        let setup = session
            .actor
            .process_conversation_turn_with_recovery(
                "NJ22E-source-setup",
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
                &mut Default::default(),
            )
            .await;
        assert!(
            matches!(
                setup,
                Ok(TurnOutcome::Completed {
                    structured_output: None,
                    ..
                })
            ),
            "NJ22E Selected setup uses an ordinary production-Inactive capture"
        );
        assert_eq!(
            server.messages_request_count(),
            1,
            "NJ22E exactly one separately recorded source-setup request"
        );
        tokio::time::timeout(NATIVE_TIMEOUT, async {
            loop {
                let notified = session.native_end_processed.notified();
                if session
                    .native_ended
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("NJ22E setup native evidence End observed");
        session.actor.chat_state_handle.get_conversation().await;
        let source = session
            .actor
            .chat_state_handle
            .read_native_history()
            .await
            .unwrap()
            .checkpoint
            .expect("NJ22E real setup capture exists");
        assert!(
            !source.ledger.groups.is_empty(),
            "NJ22E setup supplies group qualification"
        );
        assert!(
            source
                .active
                .dispositions
                .values()
                .all(|action| action != "K" && action != "Keep"),
            "NJ22E Selected starts without a retained KEEP obligation"
        );
        for binding in &source.source.producing_bindings {
            let origin: Value =
                serde_json::from_slice(&source.blobs[&binding.origin_ref.digest]).unwrap();
            assert_eq!(
                origin["origin"]["status"], "Unknown",
                "NJ22E setup has no qualified KEEP origin"
            );
        }
        println!(
            "NJ22E_SOURCE_SETUP {}",
            json!({"request_count":1,
            "source_blocks":source.source.ordered_blocks.len(),
            "groups":source.ledger.groups.len(),"retained_KEEP":false,"origin":"Unknown"})
        );
    }
    let tokens = vec![
        (session.actor.session_id_string(), "<session-id>"),
        (
            session.directory.path().to_string_lossy().into_owned(),
            "<session-dir>",
        ),
        (
            session
                .directory
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            "<session-token>",
        ),
        (
            session._models.path().to_string_lossy().into_owned(),
            "<models-dir>",
        ),
    ];
    let schemas = [
        json!({"type":"object","description":"First complete schema","properties":{"answer":{"type":"string","description":"First answer description","default":"first-default"}},"required":["answer"],"additionalProperties":false}),
        json!({"type":"object","description":"Second complete schema","properties":{"answer":{"type":"string","description":"Changed answer description","default":"second-default"}},"required":["answer"],"additionalProperties":false}),
    ];
    let mut prior: Option<(NativeBlobRef, Arc<[u8]>, NativeEligibleSnapshot)> = None;
    for (leg, schema) in schemas.into_iter().enumerate() {
        let mut frames = native_history_frames();
        frames[0]["message"]["id"] = json!(format!("msg_nj22e_{leg}"));
        for frame in &mut frames {
            let Some(block) = frame.get_mut("content_block") else {
                continue;
            };
            if block["type"] == "server_tool_use" {
                block["id"] = json!(format!("srvtoolu_nj22e_{leg}"));
            } else if block["type"] == "tool_search_tool_result" {
                block["tool_use_id"] = json!(format!("srvtoolu_nj22e_{leg}"));
                block["content"]["tool_references"] = json!([
                    {"type":"tool_reference","tool_name":"alpha__lookup"},
                    {"type":"tool_reference","tool_name":"zeta__fetch"},
                ]);
            }
        }
        let terminal = frames.len() - 2;
        frames[terminal]["delta"]["stop_reason"] = json!("tool_use");
        frames.splice(terminal..terminal, [
            json!({"type":"content_block_start","index":5,"content_block":{"type":"tool_use","id":format!("toolu_nj22e_{leg}"),"name":"StructuredOutput","input":{}}}),
            json!({"type":"content_block_delta","index":5,"delta":{"type":"input_json_delta","partial_json":"{\"answer\":\"done\"}"}}),
            json!({"type":"content_block_stop","index":5}),
        ]);
        server.enqueue_response("/v1/messages", native_history_script(frames));
        session
            .actor
            .chat_state_handle
            .push_user_message_and_ack(ConversationItem::user(
                "return the schema-valid final answer",
            ))
            .await;
        let before_requests = server.messages_request_count();
        let (before_attempts, before_ends) = {
            let events = session.observed.lock().unwrap();
            (
                events
                    .iter()
                    .filter(|event| {
                        matches!(
                            event,
                            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                                evidence: NativeEvidenceEvent::Attempt(_),
                                ..
                            }
                        )
                    })
                    .count(),
                events
                    .iter()
                    .filter(|event| {
                        matches!(
                            event,
                            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                                evidence: NativeEvidenceEvent::End,
                                ..
                            }
                        )
                    })
                    .count(),
            )
        };
        let before_hold = {
            let state = session.actor.state.lock().await;
            json!({"latch":state.message_delivery.held_input.latch.is_some(),"entries":state.message_delivery.held_input.entries.len(),"pending_inputs":state.pending_inputs.len(),"pending_notifications":state.pending_notifications.len()})
        };
        let mut sampling = super::turn::TurnSampling::default();
        let mut salvage = length_salvage::LengthSalvage::new(None);
        let request_id = format!("NJ22E-schema-{leg}");
        let outcome = match route {
            Nj22eRoute::Selected => {
                session
                    .actor
                    .session_turn_active
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let domain = NativeReplayDomain {
                    backend: xai_grok_sampling_types::ApiBackend::Messages,
                    dialect: NativeReplayDialect::Messages,
                    model: "test".into(),
                    row: "test".into(),
                    provider: "offline".into(),
                    deployment: "loopback".into(),
                    deployment_revision: "1".into(),
                    endpoint: format!("{}/messages", server.url()),
                    principal: "nonsecret-fixture".into(),
                };
                let result = super::switch_projection::HISTORY_S3_TEST_DOMAIN
                    .scope(
                        domain,
                        super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                            NativeHistoryRequirement::Selected,
                            session.actor.process_conversation_turn_with_recovery(
                                &request_id,
                                None,
                                None,
                                Some(schema.clone()),
                                &mut salvage,
                                &mut sampling,
                            ),
                        ),
                    )
                    .await;
                session
                    .actor
                    .session_turn_active
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                result
            }
            Nj22eRoute::Inactive => {
                assert!(
                    super::switch_projection::HISTORY_S3_TEST_DOMAIN
                        .try_with(|_| ())
                        .is_err()
                );
                assert!(
                    super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                        .try_with(|_| ())
                        .is_err()
                );
                session
                    .actor
                    .process_conversation_turn_with_recovery(
                        &request_id,
                        None,
                        None,
                        Some(schema.clone()),
                        &mut salvage,
                        &mut sampling,
                    )
                    .await
            }
        };
        let local_code = outcome
            .as_ref()
            .err()
            .and_then(|error| error.data.as_ref())
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str);
        let refusal = outcome
            .as_ref()
            .err()
            .and_then(|error| error.data.as_ref())
            .and_then(|data| data.get("message"))
            .and_then(Value::as_str);
        let attempts = session
            .observed
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                        evidence: NativeEvidenceEvent::Attempt(_),
                        ..
                    }
                )
            })
            .count();
        println!(
            "NJ22E_TURN_REACH {}",
            json!({"route":if matches!(route, Nj22eRoute::Selected) {"Selected"} else {"Inactive"},"leg":leg,"request_delta":server.messages_request_count()-before_requests,"native_attempts":attempts-before_attempts,"local_code":local_code,"refusal":refusal})
        );
        assert!(
            outcome.is_ok(),
            "NJ22E real schema turn must complete; refusal={refusal:?}; code={local_code:?}"
        );
        let ordinary = match outcome.as_ref().unwrap() {
            TurnOutcome::Completed {
                tools_called,
                structured_output: Some(Ok(value)),
                stop,
            } => {
                assert_eq!(
                    value,
                    &json!({"answer":"done"}),
                    "NJ22E normal validated StructuredOutput completion"
                );
                let stop_kind = match stop {
                    CompletedStop::EndTurn => "EndTurn",
                    CompletedStop::MaxTokens => "MaxTokens",
                    CompletedStop::Refusal(_) => "Refusal",
                    CompletedStop::ContextWindowExceeded => "ContextWindowExceeded",
                };
                json!({"class":"Completed","tools_called":tools_called,"structured_output":value,"stop":stop_kind})
            }
            _ => panic!("NJ22E normal schema/tool completion required"),
        };
        assert_eq!(
            server.messages_request_count() - before_requests,
            1,
            "NJ22E exactly one real Messages request per schema"
        );
        tokio::time::timeout(NATIVE_TIMEOUT, async {
            loop {
                let notified = session.native_end_processed.notified();
                let ends = session
                    .observed
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| {
                        matches!(
                            event,
                            xai_grok_sampler::SamplingEvent::NativeAttemptEvidence {
                                evidence: NativeEvidenceEvent::End,
                                ..
                            }
                        )
                    })
                    .count();
                if ends > before_ends {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("NJ22E native evidence End observed");
        session.actor.chat_state_handle.get_conversation().await;
        let (respond_to, ack) = tokio::sync::oneshot::channel();
        session
            .persistence
            .tx
            .send(PersistenceMsg::FlushAndAck { respond_to })
            .unwrap();
        let flush_and_ack = tokio::time::timeout(NATIVE_TIMEOUT, ack)
            .await
            .unwrap()
            .unwrap()
            .is_ok();
        assert!(
            flush_and_ack,
            "NJ22E real PersistenceMsg::FlushAndAck succeeds"
        );
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            session.directory.path().to_path_buf(),
        );
        let full = adapter
            .load_session(&session.actor.session_info)
            .await
            .unwrap();
        let full_checkpoint = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .expect("NJ22E full reader native generation");
        let light = adapter
            .load_session_without_updates(&session.actor.session_info)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap(),
            "NJ22E full and light readers agree"
        );
        let checkpoint = adapter
            .read_native_history(&session.actor.session_info)
            .await
            .unwrap()
            .checkpoint
            .expect("NJ22E accepted source reaches a real disk generation");
        let light_checkpoint = checkpoint.clone();
        let checkpoint = full_checkpoint;
        checkpoint.matches_history(&full.chat_history).unwrap();
        checkpoint.matches_history(&light.chat_history).unwrap();
        assert!(
            !checkpoint.source.ordered_blocks.is_empty(),
            "NJ22E nonempty native source accepted"
        );
        assert_eq!(
            checkpoint.source.responses.last().unwrap().status,
            NativeResponseStatus::Accepted,
            "NJ22E real decoder/actor source acceptance"
        );
        let bodies = server.request_bodies();
        let body = bodies.last().unwrap();
        let date_present = serde_json::to_string(body)
            .unwrap()
            .contains("Today's date: ");
        let mut normalized_body = body.clone();
        nj22e_normalize(&mut normalized_body, &tokens);
        let body_digest = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&nj22e_canonical(&normalized_body)).unwrap())
        );
        let after_hold = {
            let state = session.actor.state.lock().await;
            json!({"latch":state.message_delivery.held_input.latch.is_some(),"entries":state.message_delivery.held_input.entries.len(),"pending_inputs":state.pending_inputs.len(),"pending_notifications":state.pending_notifications.len(),"parent_stamps":state.message_delivery.held_input.parent_stamps.len(),"terminal":state.message_delivery.held_input.terminal,"refusal":state.message_delivery.held_input.refusal.is_some()})
        };
        if matches!(route, Nj22eRoute::Inactive) {
            tokio::task::yield_now().await;
            let accounting_count = notifications.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(
                accounting_count, 0,
                "NJ22E production Inactive emits no nativeHistoryAccounting plan notification"
            );
            assert!(
                local_code.is_none(),
                "NJ22E production Inactive has no local refusal"
            );
            let pin = json!({"body_digest":body_digest,"ordinary_outcome":ordinary,"usage":{"input_tokens":sampling.input_tokens,"output_tokens":sampling.output_tokens,"cache_read_tokens":sampling.cache_read_tokens},"holds_before":before_hold,"holds_after":after_hold,"cleanup":{"native_evidence_End":session.native_ended.load(std::sync::atomic::Ordering::SeqCst),"PersistenceMsg::FlushAndAck":flush_and_ack},"refusal":{"class":"Completed","local_codes":[]},"owner_absent":super::switch_projection::HISTORY_S3_TEST_DOMAIN.try_with(|_| ()).is_err() && super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.try_with(|_| ()).is_err(),"plan_absent":accounting_count==0,"nativeHistoryAccounting_count":accounting_count});
            let digest = format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&nj22e_canonical(&pin)).unwrap())
            );
            println!(
                "NJ22E_INACTIVE_PIN {}",
                json!({"leg":leg,"digest":digest,"fields":pin,"date_token_present":date_present,"normalization":[{"token":"Today's date value","location":"all parsed body strings","placeholder":"<local-date>"},{"token":"session id","location":"all parsed body strings","placeholder":"<session-id>"},{"token":"session directory","location":"all parsed body strings","placeholder":"<session-dir>"},{"token":"session directory basename","location":"all parsed body strings","placeholder":"<session-token>"},{"token":"model manager directory","location":"all parsed body strings","placeholder":"<models-dir>"}]})
            );
        }
        let expected_schema = encode_native(&schema, NATIVE_SOURCE_BYTES).unwrap();
        let expected_digest = format!("{:x}", Sha256::digest(&expected_schema));
        let producing = checkpoint.source.producing_bindings.last().unwrap();
        let find_snapshot = |loaded: &xai_chat_state::persistence::native::NativeCheckpoint| {
            loaded
                .source
                .eligible_snapshots
                .iter()
                .find_map(|reference| {
                    let snapshot: NativeEligibleSnapshot =
                        serde_json::from_slice(&loaded.blobs[&reference.digest]).unwrap();
                    (snapshot.namespace_kind == NativeNamespaceKind::GrokBuild
                        && snapshot.qualified_namespace == "grok_build"
                        && snapshot.child_name == "StructuredOutput"
                        && snapshot.binding == producing.origin_ref)
                        .then(|| (reference.clone(), snapshot))
                })
        };
        let (reference, snapshot) = find_snapshot(&checkpoint)
            .expect("NJ22E exact durable StructuredOutput snapshot must exist");
        for (reader, loaded) in [("full", &checkpoint), ("light", &light_checkpoint)] {
            let (reader_reference, reader_snapshot) = find_snapshot(loaded)
                .expect("NJ22E both readers resolve the durable StructuredOutput snapshot");
            assert_eq!(
                reader_reference, reference,
                "NJ22E {reader} reader snapshot reference"
            );
            assert_eq!(
                reader_snapshot, snapshot,
                "NJ22E {reader} reader exact snapshot"
            );
            assert_eq!(
                (
                    snapshot.version,
                    snapshot.namespace_kind,
                    snapshot.qualified_namespace.as_str(),
                    snapshot.child_name.as_str()
                ),
                (
                    1,
                    NativeNamespaceKind::GrokBuild,
                    "grok_build",
                    "StructuredOutput"
                ),
                "NJ22E {reader} stored identity contract"
            );
            assert_eq!(
                loaded.blobs[&snapshot.schema.digest].as_ref(),
                expected_schema.as_slice(),
                "NJ22E exact actual complete schema bytes in {reader} reader"
            );
            assert_eq!(
                snapshot.schema.digest, expected_digest,
                "NJ22E exact actual complete schema digest in {reader} reader"
            );
            assert_eq!(
                (snapshot.schema.kind.as_str(), snapshot.schema.byte_len),
                ("eligible_schema", expected_schema.len() as u64)
            );
            let snapshot_bytes = &loaded.blobs[&reader_reference.digest];
            assert_eq!(reader_reference.byte_len, snapshot_bytes.len() as u64);
            assert_eq!(
                reader_reference.digest,
                format!("{:x}", Sha256::digest(snapshot_bytes))
            );
            assert_eq!(
                snapshot.binding, producing.origin_ref,
                "NJ22E {reader} checked producing-binding reference"
            );
            let binding_bytes = loaded
                .blobs
                .get(&snapshot.binding.digest)
                .expect("NJ22E producing-binding blob resolves");
            assert_eq!(snapshot.binding.kind, "producing_binding");
            assert_eq!(snapshot.binding.byte_len, binding_bytes.len() as u64);
            assert_eq!(
                snapshot.binding.digest,
                format!("{:x}", Sha256::digest(binding_bytes))
            );
        }
        let declarations = body["tools"].as_array().unwrap();
        let current_snapshots: Vec<NativeEligibleSnapshot> = checkpoint
            .source
            .eligible_snapshots
            .iter()
            .map(|reference| serde_json::from_slice(&checkpoint.blobs[&reference.digest]).unwrap())
            .filter(|snapshot: &NativeEligibleSnapshot| snapshot.binding == producing.origin_ref)
            .collect();
        let schema_declarations: Vec<_> = declarations
            .iter()
            .filter(|tool| tool.get("input_schema").is_some())
            .collect();
        assert!(
            schema_declarations
                .iter()
                .any(|tool| tool["name"] == "StructuredOutput"),
            "NJ22E real carrier includes the built-in declaration"
        );
        let mut stored_current_identity_coverage = 0;
        let mut existing_placeholder_count = 0;
        for declaration in &schema_declarations {
            let expected_name = declaration["name"].as_str().unwrap();
            if expected_name == "DeferredToolPlaceholder" {
                assert_eq!(
                    declaration["input_schema"],
                    json!({"type":"object","properties":{}}),
                    "NJ22E preserves the existing S7 placeholder declaration"
                );
                assert_eq!(declaration["defer_loading"], true);
                existing_placeholder_count += 1;
                continue;
            }
            let identity = current_snapshots.iter().find(|snapshot| {
                if snapshot.namespace_kind == NativeNamespaceKind::Mcp {
                    format!("{}__{}", snapshot.qualified_namespace, snapshot.child_name) == expected_name
                } else {
                    snapshot.child_name == expected_name
                }
            }).expect("NJ22E plan-authorized carrier has an identity for every schema-bearing declaration");
            let complete =
                encode_native(&declaration["input_schema"], NATIVE_SOURCE_BYTES).unwrap();
            assert_eq!(
                checkpoint.blobs[&identity.schema.digest].as_ref(),
                complete.as_slice(),
                "NJ22E exact declaration coverage for {expected_name}"
            );
            stored_current_identity_coverage += 1;
        }
        assert_eq!(
            existing_placeholder_count, 1,
            "NJ22E existing admitted placeholder is singular"
        );
        assert_eq!(
            stored_current_identity_coverage + existing_placeholder_count,
            schema_declarations.len(),
            "NJ22E every schema-bearing carrier entry is accounted for"
        );
        let checked_plan_identity_coverage = if matches!(route, Nj22eRoute::Selected) {
            tokio::task::yield_now().await;
            assert_eq!(
                notifications.load(std::sync::atomic::Ordering::SeqCst),
                leg + 1,
                "NJ22E Selected publishes one real checked_bound plan per schema turn"
            );
            Some(schema_declarations.len())
        } else {
            None
        };
        if let Some((previous_ref, previous_bytes, previous_snapshot)) = &prior {
            assert_ne!(
                snapshot.schema.digest, previous_snapshot.schema.digest,
                "NJ22E changed complete schema has a distinct digest"
            );
            assert_ne!(
                &reference, previous_ref,
                "NJ22E changed complete schema has a distinct snapshot reference"
            );
            let old = std::fs::read(
                session
                    .directory
                    .path()
                    .join("native_history/blobs")
                    .join(format!("{}.json", previous_ref.digest)),
            )
            .unwrap();
            assert_eq!(
                old.as_slice(),
                previous_bytes.as_ref(),
                "NJ22E prior durable snapshot remains byte-identical"
            );
            let old_schema = std::fs::read(
                session
                    .directory
                    .path()
                    .join("native_history/blobs")
                    .join(format!("{}.json", previous_snapshot.schema.digest)),
            )
            .unwrap();
            assert_eq!(
                format!("{:x}", Sha256::digest(&old_schema)),
                previous_snapshot.schema.digest,
                "NJ22E prior complete schema remains byte-identical"
            );
        }
        println!(
            "NJ22E_DISK_PROOF {}",
            json!({"route":if matches!(route, Nj22eRoute::Selected) {"Selected"} else {"Inactive"},"leg":leg,"request_delta":server.messages_request_count()-before_requests,"accepted_source_blocks":checkpoint.source.ordered_blocks.len(),"full_reload":true,"light_reload":true,"flush_and_ack":flush_and_ack,"schema_digest":snapshot.schema.digest,"snapshot_reference":reference,"schema_bearing_carrier_entries":schema_declarations.len(),"stored_current_identity_coverage":stored_current_identity_coverage,"existing_placeholder_count":existing_placeholder_count,"checked_plan_identity_coverage":checked_plan_identity_coverage,"nativeHistoryAccounting_count":notifications.load(std::sync::atomic::Ordering::SeqCst),"prior_unchanged":prior.is_some()})
        );
        prior = Some((
            reference.clone(),
            checkpoint.blobs[&reference.digest].clone(),
            snapshot,
        ));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn nj22e_append_selected_structured_output_identity_reaches_disk() {
    tokio::task::LocalSet::new()
        .run_until(nj22e_structured_output_disk(Nj22eRoute::Selected))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn nj22e_inactive_structured_output_snapshot_retained_pin_identical() {
    tokio::task::LocalSet::new()
        .run_until(nj22e_structured_output_disk(Nj22eRoute::Inactive))
        .await;
}

fn k3q_plain_end(marker: &str) -> Vec<Value> {
    vec![
        json!({"type":"message_start","message":{"id":format!("msg_{marker}"),"type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":format!("{marker} reply")}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]
}

fn k3q_server_call_frames(id: &str, with_result: bool) -> Vec<Value> {
    let mut frames = vec![
        json!({"type":"message_start","message":{"id":format!("msg_{id}"),"type":"message","role":"assistant","model":"u5a","content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":id,"name":"tool_search_tool_regex","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"k3q\"}"}}),
        json!({"type":"content_block_stop","index":0}),
    ];
    let text_index = if with_result {
        frames.push(json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_search_tool_result","tool_use_id":id,"content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"alpha__lookup"}]}}}));
        frames.push(json!({"type":"content_block_stop","index":1}));
        2
    } else {
        1
    };
    frames.push(json!({"type":"content_block_start","index":text_index,"content_block":{"type":"text","text":"kept assistant text"}}));
    frames.push(json!({"type":"content_block_stop","index":text_index}));
    frames.push(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":11,"output_tokens":4}}));
    frames.push(json!({"type":"message_stop"}));
    frames
}

async fn k3q_seed_server_call(server: &MockInferenceServer, frames: Vec<Value>, prompt: &str) -> U5aPrimarySession {
    server.enqueue_response("/v1/messages", native_history_script(frames));
    let mut session = U5aPrimarySession::new(server).await;
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user(prompt))
        .await;
    let actor = session.actor.clone();
    let running = tokio::task::spawn_local(async move {
        actor
            .process_conversation_turn_with_recovery(
                "k3q-seed",
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
                &mut Default::default(),
            )
            .await
    });
    tokio::time::timeout(NATIVE_TIMEOUT, session.source_acks.recv())
        .await
        .expect("k3q seed source acknowledgement")
        .expect("k3q seed source channel");
    session.release_decision.add_permits(1);
    let outcome = tokio::time::timeout(NATIVE_TIMEOUT, running)
        .await
        .expect("k3q seed turn")
        .expect("k3q seed task")
        .expect("k3q seed result");
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "k3q seed must accept the scripted end_turn ({})",
        k3q_turn_label(&outcome)
    );
    session
}

fn k3q_turn_label(outcome: &TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed { .. } => "completed",
        TurnOutcome::Cancelled { .. } => "cancelled",
        TurnOutcome::MaxTurnsReached { .. } => "max-turns",
        TurnOutcome::StationarityEnded => "stationarity",
    }
}

async fn k3q_selected_next_body(
    session: &U5aPrimarySession,
    server: &MockInferenceServer,
    req_id: &str,
    user_text: &str,
) -> Result<Value, acp::Error> {
    let before = server.messages_request_count();
    server.enqueue_response("/v1/messages", native_history_script(k3q_plain_end(req_id)));
    session.release_decision.add_permits(1);
    session
        .actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user(user_text))
        .await;
    session
        .actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (respond_to, flushed) = tokio::sync::oneshot::channel();
    session
        .chat_proxy
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    tokio::time::timeout(NATIVE_TIMEOUT, flushed)
        .await
        .expect("k3q flush")
        .expect("k3q flush channel")
        .expect("k3q flush result");
    let domain = xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain {
        backend: xai_grok_sampling_types::ApiBackend::Messages,
        dialect: xai_grok_sampling_types::conversation::native_search_history::NativeReplayDialect::Messages,
        model: "u5a".into(),
        row: "u5a".into(),
        provider: "offline".into(),
        deployment: "loopback".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", server.url()),
        principal: "nonsecret-fixture".into(),
    };
    let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = captured.clone();
    let actor = session.actor.clone();
    let req = req_id.to_string();
    let outcome = tokio::time::timeout(
        NATIVE_TIMEOUT,
        super::switch_projection::HISTORY_S3_TEST_DOMAIN.scope(
            domain,
            super::switch_projection::HISTORY_S3_TEST_REQUIREMENT.scope(
                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
                async move {
                    let mut prepare = |request: &mut xai_grok_sampling_types::ConversationRequest,
                                       _: &xai_chat_state::RequestTransportBinding| {
                        *slot.borrow_mut() = Some(request.clone());
                        Ok(())
                    };
                    actor
                        .process_conversation_turn_for_native_history_test(
                            &req,
                            None,
                            None,
                            None,
                            &mut length_salvage::LengthSalvage::new(None),
                            &mut Default::default(),
                            &mut prepare,
                        )
                        .await
                },
            ),
        ),
    )
    .await
    .expect("k3q selected turn timed out");
    session
        .actor
        .session_turn_active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let outcome = outcome?;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "k3q selected next turn must send ({})",
        k3q_turn_label(&outcome)
    );
    assert_eq!(server.messages_request_count(), before + 1);
    let request = captured
        .borrow()
        .clone()
        .expect("k3q selected send captured the finalized request");
    let encoded = request
        .encoded
        .as_ref()
        .expect("k3q selected send has the final carrier bytes");
    let body: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
    assert_eq!(
        server.request_bodies().last().expect("k3q http body"),
        &body,
        "the mock server's last body is the checked final carrier"
    );
    Ok(body)
}

pub(crate) async fn k3q_leftover_pending_projected_out() {
    let abandoned_id = "srvtoolu_k3q_abandoned";
    let server = MockInferenceServer::start().await.unwrap();
    let session = k3q_seed_server_call(
        &server,
        k3q_server_call_frames(abandoned_id, false),
        "seed an abandoned server call",
    )
    .await;
    let (_, source_before, _, ledger_before) = u5a_disk_parts(&session);
    let groups = ledger_before["groups"].as_array().expect("k3q groups");
    assert!(
        groups.iter().any(|group| group["state"] == "AbandonedPending"),
        "unmatched end_turn server call is abandoned, groups={groups:?}"
    );
    assert!(
        source_before.to_string().contains(abandoned_id),
        "abandoned source retains the server call"
    );
    assert!(
        !ledger_before["lifecycle"]["terminal"]
            .as_object()
            .expect("k3q terminal map")
            .is_empty(),
        "abandoned seed records terminal metadata"
    );
    let abandoned = k3q_selected_next_body(
        &session,
        &server,
        "k3q-abandoned-next",
        "fresh k3q input after abandonment",
    )
    .await
    .expect("abandoned next send");
    let abandoned_text = abandoned.to_string();
    assert!(
        !abandoned_text.contains(abandoned_id),
        "actual next body omits the abandoned pending member: {abandoned_text}"
    );
    assert!(
        !abandoned_text.contains("Historical search"),
        "omission does not fabricate a historical stand-in: {abandoned_text}"
    );
    assert!(abandoned_text.contains("kept assistant text"));
    assert!(abandoned_text.contains("fresh k3q input after abandonment"));
    let (_, source_after, _, ledger_after) = u5a_disk_parts(&session);
    assert_eq!(
        source_before["responses"][0], source_after["responses"][0],
        "send-only omission leaves the sealed source response unchanged"
    );
    assert!(source_after.to_string().contains(abandoned_id));
    assert!(
        ledger_after["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|group| group["state"] == "AbandonedPending"),
        "terminal abandoned state is not reopened by the next send"
    );
    drop(session);

    let completed_id = "srvtoolu_k3q_completed";
    let completed_server = MockInferenceServer::start().await.unwrap();
    let completed_session = k3q_seed_server_call(
        &completed_server,
        k3q_server_call_frames(completed_id, true),
        "seed a completed server call",
    )
    .await;
    let (_, _, _, completed_ledger) = u5a_disk_parts(&completed_session);
    let completed_groups = completed_ledger["groups"].as_array().expect("k3q completed groups");
    assert!(
        completed_groups.iter().any(|group| group["state"] == "Completed"),
        "a matched result is no longer abandoned, groups={completed_groups:?}"
    );
    assert!(
        !completed_groups.iter().any(|group| group["state"] == "AbandonedPending"),
        "completed seed has no abandoned group"
    );
    let completed = k3q_selected_next_body(
        &completed_session,
        &completed_server,
        "k3q-completed-next",
        "fresh k3q input after completion",
    )
    .await
    .expect("completed next send");
    let completed_text = completed.to_string();
    assert!(
        completed_text.contains(completed_id) || completed_text.contains("Historical search"),
        "once the member is no longer abandoned the next body still represents it: {completed_text}"
    );
    assert!(completed_text.contains("fresh k3q input after completion"));
}

fn k3q_checkpoint_raws(checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint) -> Vec<String> {
    checkpoint
        .source
        .ordered_blocks
        .iter()
        .filter_map(|block| {
            checkpoint
                .blobs
                .get(&block.block.digest)
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        })
        .collect()
}

fn k3q_overflow_error() -> xai_grok_sampler::SamplingErrorInfo {
    xai_grok_sampler::SamplingErrorInfo {
        kind: xai_grok_sampler::SamplingErrorKind::Api,
        status_code: Some(400),
        message: "prompt is too long".into(),
        is_retryable: false,
        retry_after_secs: None,
        should_retry: None,
        error_code: None,
        model_metadata: Some(xai_grok_sampling_types::ResponseModelMetadata {
            context_window: Some(50_000),
            max_completion_tokens: None,
            models_etag: None,
        }),
        empty_response_context: None,
        doom_loop_triggers: None,
        doom_loop_aborted_at_chunk: None,
        credential: xai_grok_sampling_types::SentCredential::Sent,
    }
}

pub(crate) async fn k3q_pre_loss_compaction_and_backing() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let retained_id = "srvtoolu_native_history";
    let unretained_id = "srvtoolu_k3q_unretained";
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
    let session = NativeHistorySession::new(&server).await;
    session.sample().await;
    let before_requests = server.messages_request_count();
    let retained = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .expect("retained native read")
        .checkpoint
        .expect("real capture retained a checkpoint");
    let retained_raws = k3q_checkpoint_raws(&retained);
    assert!(
        retained_raws.iter().any(|raw| raw.contains(retained_id)),
        "backed native source keeps the captured server call"
    );
    assert!(
        retained_raws.iter().all(|raw| !raw.contains("cache_control")),
        "native source blocks do not gain a cache marker"
    );
    let lineage = retained.record.lineage.id.clone();
    let request_id = xai_grok_sampler::RequestId::random();
    let lease = session
        .actor
        .chat_state_handle
        .begin_native_capture(lineage, request_id.as_str().into(), 2)
        .await
        .expect("second capture lease");
    let unretained_raw = json!({
        "type":"server_tool_use","id":unretained_id,"name":"tool_search_tool_regex","input":{"query":"unretained"}
    });
    let parked = NativeAttemptEvidence {
        attempt: 1,
        admitted: false,
        response_started: true,
        provider_response_id: Some(json!("msg_k3q_unretained")),
        source_stop_reason: Some("end_turn".into()),
        stream_complete: true,
        status: NativeResponseStatus::Accepted,
        blocks: vec![NativeCapturedBlock {
            wire_index: 0,
            arrival_ordinal: 0,
            raw: unretained_raw.to_string(),
            partial_json: None,
            state: NativeBlockState::ClosedFaithful,
        }],
        usage: std::collections::BTreeMap::new(),
        messages_metadata: NativeMessagesCapture::CompatibilityUnrecorded,
        latency_ms: Some(1),
        http_dispatches: 1,
        observed_bytes: unretained_raw.to_string().len() as u64,
        failed_block: None,
        view_roles: Vec::new(),
        view_digests: Vec::new(),
    };
    let ack = session
        .actor
        .chat_state_handle
        .append_native_evidence(
            request_id.as_str().into(),
            lease.clone(),
            NativeEvidenceEvent::Attempt(std::sync::Arc::new(parked)),
        )
        .await
        .expect("unadmitted evidence stays pending");
    assert!(
        matches!(ack, xai_chat_state::persistence::native::NativeAppendAck::Unchanged),
        "unadmitted evidence is not a retained checkpoint write"
    );
    assert!(session.actor.chat_state_handle.native_source_unretained().await);
    let item = xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(unretained_raw.clone())
        .expect("unretained server call decodes");
    session
        .actor
        .chat_state_handle
        .push_model_output(ConversationItem::Discovery { item });
    session.actor.chat_state_handle.record_token_usage(80_000);
    assert!(session.actor.should_compact_on_error(&k3q_overflow_error()).await);
    let mut binding = session
        .actor
        .chat_state_handle
        .capture_transport_binding()
        .await
        .expect("transport binding");
    let refused = tokio::time::timeout(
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
    .expect("pre-loss compaction decision");
    let code = refused.as_ref().err().and_then(|error| {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
    });
    assert_eq!(
        code,
        Some("native_history_pre_loss_compaction"),
        "compaction is refused while native evidence is unretained"
    );
    assert_eq!(server.messages_request_count(), before_requests);
    let history = serde_json::to_string(
        &session.actor.chat_state_handle.get_conversation().await,
    )
    .unwrap();
    assert!(
        history.contains(unretained_id),
        "the unretained call stays in the conversation"
    );
    let after_refusal = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let after_refusal_raws = k3q_checkpoint_raws(&after_refusal);
    assert_eq!(after_refusal_raws, retained_raws);
    assert!(after_refusal_raws.iter().all(|raw| !raw.contains(unretained_id)));

    session
        .actor
        .chat_state_handle
        .append_native_evidence(
            request_id.as_str().into(),
            lease,
            NativeEvidenceEvent::End,
        )
        .await
        .expect("release the unretained lease");
    assert!(!session.actor.chat_state_handle.native_source_unretained().await);
    let mut history_items = session.actor.chat_state_handle.get_conversation().await;
    history_items.insert(
        0,
        ConversationItem::system("Preserve the captured native source."),
    );
    session
        .actor
        .chat_state_handle
        .replace_conversation(history_items);
    server.set_response(
        "<summary>Retain the captured native server call and its backed source.</summary>".repeat(8),
    );
    let source_ref = {
        let current: Value = serde_json::from_slice(
            &std::fs::read(session.directory.path().join("native_history/current.json")).unwrap(),
        )
        .unwrap();
        current["source"].clone()
    };
    let source_before = native_blob(session.directory.path(), &source_ref);
    let cleaned = tokio::time::timeout(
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
    .expect("retained compaction decision");
    assert!(
        matches!(cleaned, Ok(SamplerFailureRecovery::CompactAndResubmit)),
        "retained source allows compaction, code={:?}",
        cleaned.as_ref().err().and_then(|error| error.data.as_ref()).map(|data| data.to_string())
    );
    let source_after = native_blob(session.directory.path(), &source_ref);
    assert_eq!(
        source_after, source_before,
        "compaction cleans the view without rewriting the retained native source"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_ordered_checkpoint_emits_each_block_once() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.scope((), async {
    tokio::task::LocalSet::new().run_until(async {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
    let session = NativeHistorySession::new(&server).await;
    session.sample().await;
    let checkpoint = session
        .actor
        .chat_state_handle
        .read_native_history()
        .await
        .expect("ordered checkpoint read")
        .checkpoint
        .expect("capture retained a checkpoint");
    let raws = k3q_checkpoint_raws(&checkpoint);
    let mut seen = std::collections::BTreeSet::new();
    assert!(raws.len() >= 2, "the captured exchange has more than one block");
    for raw in &raws {
        assert!(seen.insert(raw.clone()), "each source block is stored once");
    }
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
        "ordered fidelity keeps the production selector that K5 switched on"
    );
    }).await;
    }).await
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_actual_outgoing_bytes_require_plan() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.scope((), async {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected
    );
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected,
        "a fresh production request selects native search"
    );
    let inactive = xai_chat_state::NativeHistoryEntry::send_only(NativeHistoryRequirement::Inactive);
    assert!(super::switch_projection::native_history_inactive_adapter(&inactive, None).is_ok());
    let selected = xai_chat_state::NativeHistoryEntry::send_only(NativeHistoryRequirement::Selected);
    assert!(
        super::switch_projection::native_history_inactive_adapter(&selected, None).is_err(),
        "Selected outgoing bytes without a plan are refused"
    );
    }).await
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_pending_input_and_compaction_respect_lifecycle() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.scope((), async {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected
    );
    tokio::task::LocalSet::new()
        .run_until(k3q_pre_loss_compaction_and_backing())
        .await;
    }).await
}

#[test]
fn native_history_paused_a_binding_and_fresh_b_policy() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_pause_turn_sse(
                    "partial answer before the pause",
                ),
            );
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("resubmit must not run"),
            );
            let actor = super::length_salvage_tests::salvage_test_actor_on_backend(
                &server,
                0,
                256_000,
                xai_grok_sampling_types::ApiBackend::Messages,
                true,
            )
            .await;
            let outcome = super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                .scope(
                    NativeHistoryRequirement::Inactive,
                    super::length_salvage_tests::run_prompt(&actor, "pause-w14"),
                )
                .await;
            let err = outcome.expect_err("a paused turn ends as the typed incomplete result");
            assert_eq!(
                crate::sampling::error::error_kind_from_error(&err),
                Some(xai_grok_sampler::SamplingErrorKind::IncompleteTurn),
                "pause error was {err}"
            );
            assert!(format!("{err}").contains("pause_turn"));
            assert_eq!(server.messages_request_count(), 1);
            let body = server.request_bodies()[0].to_string();
            assert!(body.contains("write out the numbers"));
            assert_eq!(
                super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
                NativeHistoryRequirement::Selected,
                "the pause result keeps the production selector that K5 switched on"
            );
            let projection = super::BridgeDeclarationProjection::prepared(
                super::ToolSpecBundle::default(),
                Default::default(),
            );
            let mut fresh_b = xai_grok_sampling_types::ConversationRequest {
                items: vec![ConversationItem::Discovery {
                    item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(
                        serde_json::json!({
                            "type":"server_tool_use",
                            "id":"srvtoolu_fresh_b",
                            "name":"tool_search_tool_regex",
                            "input":{"query":"fresh-b query"}
                        }),
                    )
                    .unwrap(),
                }],
                ..Default::default()
            };
            super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
                .scope(NativeHistoryRequirement::Selected, async {
                    let stored = super::switch_projection::select_native_history(
                        xai_grok_sampling_types::ApiBackend::Messages,
                        true,
                        xai_grok_sampling_types::SearchAdmission::for_row(true, &fresh_b.tools)
                            .has_searchable_tools,
                    );
                    actor
                        .project_bridge_declarations(
                            &mut fresh_b,
                            &xai_grok_sampling_types::ApiBackend::Messages,
                            true,
                            &projection,
                            stored,
                        )
                        .unwrap();
                })
                .await;
            let fresh_b_body = serde_json::to_string(&fresh_b.items).unwrap();
            assert!(
                fresh_b_body.contains("Historical search recorded"),
                "the first fresh owning-primary B applies neutral policy before send"
            );
            assert!(
                !fresh_b_body.contains("fresh-b query"),
                "fresh B does not keep the discovery query"
            );
            assert_eq!(
                server.messages_request_count(),
                1,
                "paused A stays the only send; B does not resubmit it"
            );
            assert!(
                body.contains("write out the numbers"),
                "authoritative A body is unchanged"
            );
        });
    });
    })
}

async fn auxiliary_neutral_f_body() {
    tokio::task::LocalSet::new().run_until(async {
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
        let session = NativeHistorySession::new(&server).await;
        session.sample().await;
        let before = k3q_checkpoint_raws(
            &session
                .actor
                .chat_state_handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap(),
        );
        let discovery = ConversationItem::Discovery {
            item: xai_grok_sampling_types::tool_search::ToolSearchItem::from_wire(serde_json::json!({
                "type":"server_tool_use","id":"srvtoolu_aux","name":"tool_search_tool_regex","input":{"query":"secret query"}
            })).unwrap(),
        };
        let call = super::side_call::AuxCall {
            items: vec![ConversationItem::user("aux"), discovery],
            tools: super::child_tool_projection::ToolSpecBundle::without_identity(Vec::new()),
            hosted_tools: Vec::new(),
            model: "offline".into(),
            supports_search_tool: false,
            tool_search_variants: None,
            reasoning_effort: None,
            ultra_wire_effort: None,
            backend: crate::sampling::ApiBackend::Messages,
            conv_id: "aux".into(),
            req_id: "aux-1".into(),
            pending_switch: None,
            responses_dialect: None,
        };
        let selected = xai_chat_state::NativeHistoryEntry::send_only(
            xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
        );
        let request = session
            .actor
            .parent_cached_request_with_history_entry(call, &selected)
            .expect("a Selected auxiliary send uses the neutral body");
        let rendered = serde_json::to_string(&request.items).unwrap();
        assert!(rendered.contains("Historical search recorded"));
        assert!(!rendered.contains("secret query"));
        assert!(!rendered.contains("server_tool_use"));
        let after = k3q_checkpoint_raws(
            &session
                .actor
                .chat_state_handle
                .read_native_history()
                .await
                .unwrap()
                .checkpoint
                .unwrap(),
        );
        assert_eq!(after, before, "the auxiliary body does not rewrite durable native source");
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_auxiliary_send_body_uses_neutral_f() {
    auxiliary_neutral_f_body().await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_auxiliary_requests_never_commit_disposition() {
    auxiliary_neutral_f_body().await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_history_u9_u10_all_send_stays_inactive() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.scope((), async {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected,
        "K5 switches native search on"
    );
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected
    );
    auxiliary_neutral_f_body().await;
    tokio::task::LocalSet::new().run_until(async {
        let server = MockInferenceServer::start().await.unwrap();
        server.enqueue_response("/v1/messages", native_history_script(native_history_frames()));
        let session = NativeHistorySession::new(&server).await;
        session.sample().await;
        let setup = super::switch_projection::HISTORY_S3_TEST_REQUIREMENT
            .scope(NativeHistoryRequirement::Selected, session.actor.prepare_side_call())
            .await
            .expect("a forced Selected auxiliary setup is prepared");
        assert_eq!(
            setup.history_entry().requirement(),
            NativeHistoryRequirement::Selected
        );
    }).await;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected,
        "leaving the test scope restores the selected production mode"
    );
    }).await
}

#[test]
fn primary_rows_send_without_native_history_refusal() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            for (backend, path, search) in [
                (
                    xai_grok_sampling_types::ApiBackend::Responses,
                    "/v1/responses",
                    true,
                ),
                (
                    xai_grok_sampling_types::ApiBackend::Responses,
                    "/v1/responses",
                    false,
                ),
                (
                    xai_grok_sampling_types::ApiBackend::ChatCompletions,
                    "/v1/chat/completions",
                    true,
                ),
                (
                    xai_grok_sampling_types::ApiBackend::ChatCompletions,
                    "/v1/chat/completions",
                    false,
                ),
                (
                    xai_grok_sampling_types::ApiBackend::Messages,
                    "/v1/messages",
                    true,
                ),
                (
                    xai_grok_sampling_types::ApiBackend::Messages,
                    "/v1/messages",
                    false,
                ),
            ] {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    path,
                    super::length_salvage_tests::messages_stop_sse("primary answer"),
                );
                let session = NativeHistorySession::new(&server).await;
                let actor = session.actor.clone();
                if backend == xai_grok_sampling_types::ApiBackend::Messages {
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
                let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
                sampling.api_backend = backend.clone();
                sampling.supports_search_tool = search;
                actor.chat_state_handle.update_sampling_config(sampling);
                let mut entry = entry_with_search_flag("test", search);
                entry.info.api_backend = backend.clone();
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                actor.models_manager.insert_test_entry("test", entry);
                actor
                    .session_turn_active
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::user(format!(
                        "primary prompt {path}"
                    )))
                    .await;
                let mut prepare = |_request: &mut ConversationRequest, _: &xai_chat_state::RequestTransportBinding| Ok(());
                let mut salvage = super::length_salvage::LengthSalvage::new(None);
                let mut sampling_totals = Default::default();
                let outcome = actor
                    .process_conversation_turn_for_native_history_test(
                        "primary-send",
                        None,
                        None,
                        None,
                        &mut salvage,
                        &mut sampling_totals,
                        &mut prepare,
                    )
                    .await;
                let err = outcome
                    .as_ref()
                    .err()
                    .map(|error| format!("{error}"))
                    .unwrap_or_default();
                assert!(
                    !err.contains("native_history_wire_staged"),
                    "{path} search={search} refused before HTTP: {err}"
                );
                assert!(
                    !err.contains("native_history_plan_refused"),
                    "{path} search={search} plan refused before HTTP: {err}"
                );
                eprintln!(
                    "criterion 3: {path} search={search} sent without native_history_wire_staged or native_history_plan_refused"
                );
                let sent: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|request| request.path == path)
                    .collect();
                assert!(
                    !sent.is_empty(),
                    "{path} sent no primary request: {err}"
                );
                let body = serde_json::to_string(&sent[0].body).unwrap_or_default();
                assert!(
                    body.contains(&format!("primary prompt {path}")),
                    "{path} body is not the primary prompt"
                );
                assert!(
                    !body.contains("session_title") || body.contains(&format!("primary prompt {path}")),
                    "{path} capture is only a title side request"
                );
                if backend == xai_grok_sampling_types::ApiBackend::Responses {
                    assert!(body.contains("\"store\":false") || body.contains("\"store\": false"));
                    assert!(
                        !body.contains("tool_search_tool_"),
                        "Responses was built by the Messages planner: {body}"
                    );
                    eprintln!(
                        "criterion 3: Responses search={search} sent on its own dialect, not the Messages planner"
                    );
                }
                if backend == xai_grok_sampling_types::ApiBackend::ChatCompletions {
                    assert!(
                        !body.contains("tool_search_tool_"),
                        "{path} borrowed the Messages replay dialect: {body}"
                    );
                    assert!(
                        !body.contains("tool_search_tool_bm25"),
                        "Chat Completions was given the Messages replay dialect: {body}"
                    );
                    eprintln!(
                        "criterion 3: Chat Completions search={search} was not given the Messages replay dialect"
                    );
                }
                if backend == xai_grok_sampling_types::ApiBackend::Messages && search {
                    assert!(
                        body.contains("tool_search_tool_"),
                        "a Selected Messages row did not enter the search finalizer: {body}"
                    );
                    eprintln!(
                        "criterion 3: Selected Messages with searchable tools entered the finalizer"
                    );
                }
                if backend == xai_grok_sampling_types::ApiBackend::Messages && !search {
                    assert!(
                        !body.contains("tool_search_tool_"),
                        "a Messages row with supports_search_tool false entered the search finalizer: {body}"
                    );
                    eprintln!(
                        "criterion 3: Inactive Messages with supports_search_tool false did not enter the finalizer"
                    );
                }
                actor
                    .session_turn_active
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        });
    });
    })
}

#[test]
fn messages_admitted_first_turn_sends_search_declaration() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            for deferred in [false, true] {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("search answer"),
                );
                let session = NativeHistorySession::new(&server).await;
                let actor = session.actor.clone();
                actor.agent.replace(
                    super::support::test_agent_with_tools(vec![
                        xai_grok_tools::registry::types::ToolConfig::for_tool::<
                            xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                        >()
                        .with_name("warehouse_lookup"),
                    ])
                    .await,
                );
                actor
                    .agent
                    .borrow()
                    .tool_bridge()
                    .register_mcp_tools(
                        "speedread__read".into(),
                        U5aClientTool {
                            name: "speedread__read",
                            kind: xai_grok_tools::types::tool::ToolKind::Other,
                            executions: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        },
                        Some(serde_json::json!({
                            "type": "object",
                            "properties": {"targets": {"type": "array"}},
                            "required": ["targets"],
                            "additionalProperties": false
                        })),
                    )
                    .expect("register speedread tool");
                let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
                sampling.supports_search_tool = true;
                actor.chat_state_handle.update_sampling_config(sampling);
                let names: &[&str] = if deferred { &["warehouse_lookup"] } else { &[] };
                let mut entry = super::support::entry_with_deferred_tools("test", true, names);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                actor.models_manager.insert_test_entry("test", entry);
                actor
                    .session_turn_active
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::user("admitted first turn"))
                    .await;
                let mut prepare = |_request: &mut ConversationRequest, _: &xai_chat_state::RequestTransportBinding| Ok(());
                let mut salvage = super::length_salvage::LengthSalvage::new(None);
                let mut sampling_totals = Default::default();
                let outcome = actor
                    .process_conversation_turn_for_native_history_test(
                        "admitted-first",
                        None,
                        None,
                        None,
                        &mut salvage,
                        &mut sampling_totals,
                        &mut prepare,
                    )
                    .await;
                let err = outcome
                    .as_ref()
                    .err()
                    .map(|error| format!("{error}"))
                    .unwrap_or_default();
                assert!(
                    !err.contains("InvalidDeclarations"),
                    "deferred={deferred} first turn refused declarations: {err}"
                );
                let sent: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|request| request.path == "/v1/messages")
                    .collect();
                assert!(!sent.is_empty(), "deferred={deferred} sent nothing: {err}");
                let body = sent
                    .iter()
                    .filter_map(|request| serde_json::to_string(&request.body).ok())
                    .find(|body| body.contains("admitted first turn"))
                    .unwrap_or_default();
                assert!(
                    body.contains("admitted first turn"),
                    "deferred={deferred} missing primary body"
                );
                assert!(
                    body.contains("tool_search_tool_"),
                    "deferred={deferred} body does not declare the Anthropic tool-search tool: {body}"
                );
                assert!(
                    body.contains("speedread__read"),
                    "deferred={deferred} body dropped the deferred mcp tool: {body}"
                );
                assert!(
                    !body.contains("\"name\":\"search_tool\"")
                        && !body.contains("\"name\": \"search_tool\""),
                    "deferred={deferred} body still carries the old search_tool bridge"
                );
                assert!(
                    body.contains("defer_loading"),
                    "deferred={deferred} body does not defer a tool"
                );
                actor
                    .session_turn_active
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        });
    });
    })
}

#[test]
fn responses_admitted_first_turn_declares_deferred_mcp() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/responses",
                super::length_salvage_tests::messages_stop_sse("search answer"),
            );
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >()
                    .with_name("warehouse_lookup"),
                ])
                .await,
            );
            actor
                .agent
                .borrow()
                .tool_bridge()
                .register_mcp_tools(
                    "speedread__outline".into(),
                    U5aClientTool {
                        name: "speedread__outline",
                        kind: xai_grok_tools::types::tool::ToolKind::Other,
                        executions: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    },
                    Some(serde_json::json!({
                        "type": "object",
                        "properties": {"path": {"type": "string"}},
                        "required": ["path"],
                        "additionalProperties": false
                    })),
                )
                .expect("register speedread tool");
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Responses;
            sampling.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(sampling);
            let mut entry = super::support::entry_with_search_flag("test", true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Responses;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            actor.models_manager.insert_test_entry("test", entry);
            actor
                .session_turn_active
                .store(true, std::sync::atomic::Ordering::SeqCst);
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user(
                    "responses admitted first turn",
                ))
                .await;
            let mut prepare =
                |_request: &mut ConversationRequest, _: &xai_chat_state::RequestTransportBinding| {
                    Ok(())
                };
            let mut salvage = super::length_salvage::LengthSalvage::new(None);
            let mut sampling_totals = Default::default();
            let outcome = actor
                .process_conversation_turn_for_native_history_test(
                    "responses-admitted-first",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut sampling_totals,
                    &mut prepare,
                )
                .await;
            let err = outcome
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                !err.contains("native_history_wire_staged")
                    && !err.contains("native_history_plan_refused")
                    && !err.contains("InvalidDeclarations"),
                "responses first turn refused before HTTP: {err}"
            );
            let sent: Vec<_> = server
                .requests()
                .into_iter()
                .filter(|request| request.path == "/v1/responses")
                .collect();
            assert!(!sent.is_empty(), "responses sent nothing: {err}");
            let body = sent
                .iter()
                .filter_map(|request| serde_json::to_string(&request.body).ok())
                .find(|body| body.contains("responses admitted first turn"))
                .unwrap_or_default();
            assert!(
                body.contains("responses admitted first turn"),
                "missing primary responses body: {err}"
            );
            assert!(
                body.contains("\"type\":\"tool_search\"") || body.contains("\"type\": \"tool_search\""),
                "responses body does not declare tool_search: {body}"
            );
            assert!(
                body.contains("speedread__outline"),
                "responses body dropped the deferred mcp tool: {body}"
            );
            assert!(
                body.contains("defer_loading"),
                "responses body does not defer a tool: {body}"
            );
            assert!(
                body.contains("\"store\":false") || body.contains("\"store\": false"),
                "responses body does not set store false: {body}"
            );
            assert!(
                !body.contains("\"name\":\"search_tool\"")
                    && !body.contains("\"name\": \"search_tool\""),
                "responses body still carries the old search_tool bridge"
            );
            actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
        });
    });
    })
}

fn messages_discovery_pair_sse(text: &str) -> ScriptedResponse {
    let frames = vec![
        json!({"type":"message_start","message":{
            "id":"msg_discovery_live","type":"message","role":"assistant","model":"test",
            "content":[],"stop_reason":null,"usage":{"input_tokens":11,"output_tokens":0}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":{
            "type":"server_tool_use","id":"srvtoolu_live","name":"tool_search_tool_bm25","input":{}
        }}),
        json!({"type":"content_block_delta","index":0,"delta":{
            "type":"input_json_delta","partial_json":"{\"query\":\"speedread\"}"
        }}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{
            "type":"tool_search_tool_result","tool_use_id":"srvtoolu_live",
            "content":{"type":"tool_search_tool_search_result","tool_references":[
                {"type":"tool_reference","tool_name":"warehouse_lookup"}]}
        }}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{
            "input_tokens":11,"output_tokens":4
        }}),
        json!({"type":"message_stop"}),
    ];
    native_history_script(frames)
}

#[test]
fn messages_discovery_history_sends_without_stale_history() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected,
        "Selected is Messages and supports_search_tool and searchable tools. The xAI conjunct is not in this cutover."
    );
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, false),
        NativeHistoryRequirement::Inactive,
        "Messages with the search flag and no searchable tools stays Inactive"
    );
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Responses, true, true),
        NativeHistoryRequirement::Inactive
    );
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::ChatCompletions, true, true),
        NativeHistoryRequirement::Inactive
    );
    eprintln!(
        "criterion 5: Selected is Messages and supports_search_tool and searchable tools. The xAI conjunct is not in this cutover."
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                messages_discovery_pair_sse("searched the warehouse"),
            );
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("repeated the warehouse result"),
            );
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >()
                    .with_name("warehouse_lookup"),
                ])
                .await,
            );
            actor
                .agent
                .borrow()
                .tool_bridge()
                .register_mcp_tools(
                    "speedread__read".into(),
                    U5aClientTool {
                        name: "speedread__read",
                        kind: xai_grok_tools::types::tool::ToolKind::Other,
                        executions: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    },
                    Some(serde_json::json!({
                        "type": "object",
                        "properties": {"targets": {"type": "array"}},
                        "required": ["targets"],
                        "additionalProperties": false
                    })),
                )
                .expect("register speedread tool");
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            sampling.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(sampling);
            let mut entry = super::support::entry_with_search_flag("test", true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            actor.models_manager.insert_test_entry("test", entry);
            let mut run_turn = |prompt: &'static str, id: &'static str| {
                let actor = actor.clone();
                async move {
                    actor
                        .session_turn_active
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    actor
                        .chat_state_handle
                        .push_user_message_and_ack(ConversationItem::user(prompt))
                        .await;
                    let mut prepare = |_request: &mut ConversationRequest,
                                       _: &xai_chat_state::RequestTransportBinding| {
                        Ok(())
                    };
                    let mut salvage = super::length_salvage::LengthSalvage::new(None);
                    let mut sampling_totals = Default::default();
                    let outcome = actor
                        .process_conversation_turn_for_native_history_test(
                            id,
                            None,
                            None,
                            None,
                            &mut salvage,
                            &mut sampling_totals,
                            &mut prepare,
                        )
                        .await;
                    actor
                        .session_turn_active
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    outcome
                }
            };
            let first = run_turn("admitted search turn", "discovery-first").await;
            let first_err = first
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                first.is_ok(),
                "the turn that receives server_tool_use must complete: {first_err}"
            );
            let second = run_turn("discovery history turn", "discovery-history").await;
            let err = second
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                second.is_ok(),
                "discovery history refused the next Messages send: {err}"
            );
            assert!(
                !err.contains("StaleHistory")
                    && !err.contains("InvalidHistory")
                    && !err.contains("InvalidDeclarations"),
                "discovery history refused the next Messages send: {err}"
            );
            let sent: Vec<_> = server
                .requests()
                .into_iter()
                .filter(|request| request.path == "/v1/messages")
                .collect();
            let body = sent
                .iter()
                .filter_map(|request| serde_json::to_string(&request.body).ok())
                .find(|body| body.contains("discovery history turn"))
                .unwrap_or_default();
            assert!(
                body.contains("discovery history turn"),
                "discovery history sent nothing: {err}"
            );
            assert!(
                body.contains("srvtoolu_live"),
                "A green policy test and a proxied pass do not close D-1 or D-2. D-1 is closed only by Inactive non-Messages sends. D-2 is closed only when an admitted Messages first turn sends and the continuation still carries server_tool_use. body={body}"
            );
            eprintln!(
                "criterion 4: A green policy test and a proxied pass do not close D-1 or D-2. D-1 is closed only by Inactive non-Messages sends. D-2 is closed only when an admitted Messages first turn sends and the continuation still carries server_tool_use."
            );
            assert!(
                !body.contains("Historical search recorded; this history grants no current tool authority."),
                "the neutral sentence is not a successful server_tool_use replay: {body}"
            );
            assert!(
                body.contains("tool_search_tool_"),
                "continuation dropped the Anthropic tool-search declaration: {body}"
            );
            assert!(
                !body.contains("\"name\":\"search_tool\"")
                    && !body.contains("\"name\": \"search_tool\""),
                "discovery history still carries the old search_tool bridge"
            );
            eprintln!(
                "criterion 4: the neutral sentence is not success and search_tool is absent on the admitted continuation"
            );
        });
    });
    })
}

// PR36-1 (blocker on #36): an admitted Messages row with an MCP server
// attached must send on its first turn in production (Inactive). The MCP
// bridge registers search_tool and use_tool; the admitted-Messages build drops
// them, and the bridge identity guard must agree with that request.
#[test]
fn pr36_1_admitted_messages_row_with_mcp_bridge_sends_on_inactive() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Inactive,
        "production is pinned Inactive without the opt-in"
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("first turn answered"),
            );
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >()
                    .with_name("warehouse_lookup"),
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::search_tool::SearchTool,
                    >()
                    .with_name("search_tool"),
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::use_tool::UseTool,
                    >()
                    .with_name("use_tool"),
                ])
                .await,
            );
            actor
                .agent
                .borrow()
                .tool_bridge()
                .register_mcp_tools(
                    "refprobe__probe".into(),
                    U5aClientTool {
                        name: "refprobe__probe",
                        kind: xai_grok_tools::types::tool::ToolKind::Other,
                        executions: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    },
                    Some(serde_json::json!({
                        "type": "object",
                        "properties": {"target": {"type": "string"}},
                        "required": ["target"],
                        "additionalProperties": false
                    })),
                )
                .expect("register refprobe tool");
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            sampling.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(sampling);
            let mut entry = super::support::entry_with_search_flag("test", true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            actor.models_manager.insert_test_entry("test", entry);
            actor
                .session_turn_active
                .store(true, std::sync::atomic::Ordering::SeqCst);
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("probe the reference server"))
                .await;
            let mut prepare = |_request: &mut ConversationRequest,
                               _: &xai_chat_state::RequestTransportBinding| { Ok(()) };
            let mut salvage = super::length_salvage::LengthSalvage::new(None);
            let mut sampling_totals = Default::default();
            let outcome = actor
                .process_conversation_turn_for_native_history_test(
                    "pr36-1-first",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut sampling_totals,
                    &mut prepare,
                )
                .await;
            actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let err = outcome
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                outcome.is_ok(),
                "an admitted Messages row with an MCP server must send on Inactive: {err}"
            );
            let body = server
                .requests()
                .into_iter()
                .filter(|request| request.path == "/v1/messages")
                .filter_map(|request| serde_json::to_string(&request.body).ok())
                .find(|body| body.contains("probe the reference server"))
                .unwrap_or_default();
            assert!(
                body.contains("probe the reference server"),
                "the first turn reached the wire: {err}"
            );
            assert!(
                body.contains("refprobe__probe"),
                "the deferred MCP tool is declared: {body}"
            );
            assert!(
                !body.contains("\"name\":\"search_tool\"") && !body.contains("\"name\":\"use_tool\""),
                "the admitted Messages build drops the bridge tools: {body}"
            );
        });
    });
}

// PR36-1 F2(ii) (review of #36): the Selected leg. With the row-selector
// opt-in, the same admitted Messages row with an MCP server is Selected. It
// sends on its first turn, declares the deferred MCP tool, and drops the
// bridge tools, like the Inactive leg above.
#[test]
fn pr36_1_selected_admitted_messages_row_with_mcp_bridge_sends() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected,
        "the row-selector opt-in selects an admitted Messages row with a deferred tool"
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("first turn answered"),
            );
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >()
                    .with_name("warehouse_lookup"),
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::search_tool::SearchTool,
                    >()
                    .with_name("search_tool"),
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::use_tool::UseTool,
                    >()
                    .with_name("use_tool"),
                ])
                .await,
            );
            actor
                .agent
                .borrow()
                .tool_bridge()
                .register_mcp_tools(
                    "refprobe__probe".into(),
                    U5aClientTool {
                        name: "refprobe__probe",
                        kind: xai_grok_tools::types::tool::ToolKind::Other,
                        executions: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    },
                    Some(serde_json::json!({
                        "type": "object",
                        "properties": {"target": {"type": "string"}},
                        "required": ["target"],
                        "additionalProperties": false
                    })),
                )
                .expect("register refprobe tool");
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            sampling.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(sampling);
            let mut entry = super::support::entry_with_search_flag("test", true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            actor.models_manager.insert_test_entry("test", entry);
            actor
                .session_turn_active
                .store(true, std::sync::atomic::Ordering::SeqCst);
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("probe the reference server"))
                .await;
            let mut prepare = |_request: &mut ConversationRequest,
                               _: &xai_chat_state::RequestTransportBinding| { Ok(()) };
            let mut salvage = super::length_salvage::LengthSalvage::new(None);
            let mut sampling_totals = Default::default();
            let outcome = actor
                .process_conversation_turn_for_native_history_test(
                    "pr36-1-selected",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut sampling_totals,
                    &mut prepare,
                )
                .await;
            actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let err = outcome
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                outcome.is_ok(),
                "a Selected admitted Messages row with an MCP server must send: {err}"
            );
            let body = server
                .requests()
                .into_iter()
                .filter(|request| request.path == "/v1/messages")
                .filter_map(|request| serde_json::to_string(&request.body).ok())
                .find(|body| body.contains("probe the reference server"))
                .unwrap_or_default();
            assert!(
                body.contains("probe the reference server"),
                "the first turn reached the wire: {err}"
            );
            assert!(
                body.contains("refprobe__probe"),
                "the deferred MCP tool is declared: {body}"
            );
            assert!(
                !body.contains("\"name\":\"search_tool\"") && !body.contains("\"name\":\"use_tool\""),
                "the admitted Messages build drops the bridge tools: {body}"
            );
        });
    });
    })
}

#[test]
fn messages_discovery_history_inactive_twin_stays_neutral() {
    // add35 Inactive twin (ruling on #36 blocker 2): the same history with no
    // row-selector opt-in. Production is pinned Inactive, so no live
    // qualification is minted and the group goes neutral.
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Inactive,
        "production is pinned Inactive without the opt-in"
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                messages_discovery_pair_sse("searched the warehouse"),
            );
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("repeated the warehouse result"),
            );
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >()
                    .with_name("warehouse_lookup"),
                ])
                .await,
            );
            actor
                .agent
                .borrow()
                .tool_bridge()
                .register_mcp_tools(
                    "speedread__read".into(),
                    U5aClientTool {
                        name: "speedread__read",
                        kind: xai_grok_tools::types::tool::ToolKind::Other,
                        executions: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    },
                    Some(serde_json::json!({
                        "type": "object",
                        "properties": {"targets": {"type": "array"}},
                        "required": ["targets"],
                        "additionalProperties": false
                    })),
                )
                .expect("register speedread tool");
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            sampling.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(sampling);
            let mut entry = super::support::entry_with_search_flag("test", true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            actor.models_manager.insert_test_entry("test", entry);
            let mut run_turn = |prompt: &'static str, id: &'static str| {
                let actor = actor.clone();
                async move {
                    actor
                        .session_turn_active
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    actor
                        .chat_state_handle
                        .push_user_message_and_ack(ConversationItem::user(prompt))
                        .await;
                    let mut prepare = |_request: &mut ConversationRequest,
                                       _: &xai_chat_state::RequestTransportBinding| {
                        Ok(())
                    };
                    let mut salvage = super::length_salvage::LengthSalvage::new(None);
                    let mut sampling_totals = Default::default();
                    let outcome = actor
                        .process_conversation_turn_for_native_history_test(
                            id,
                            None,
                            None,
                            None,
                            &mut salvage,
                            &mut sampling_totals,
                            &mut prepare,
                        )
                        .await;
                    actor
                        .session_turn_active
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    outcome
                }
            };
            let first = run_turn("admitted search turn", "discovery-first").await;
            let first_err = first
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                first.is_ok(),
                "the turn that receives server_tool_use must complete: {first_err}"
            );
            let second = run_turn("discovery history turn", "discovery-history").await;
            let err = second
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                second.is_ok(),
                "discovery history refused the next Messages send: {err}"
            );
            assert!(
                !err.contains("StaleHistory")
                    && !err.contains("InvalidHistory")
                    && !err.contains("InvalidDeclarations"),
                "discovery history refused the next Messages send: {err}"
            );
            let sent: Vec<_> = server
                .requests()
                .into_iter()
                .filter(|request| request.path == "/v1/messages")
                .collect();
            let body = sent
                .iter()
                .filter_map(|request| serde_json::to_string(&request.body).ok())
                .find(|body| body.contains("discovery history turn"))
                .unwrap_or_default();
            assert!(
                body.contains("discovery history turn"),
                "discovery history sent nothing: {err}"
            );
            // Inactive builds no native plan, so discovery_tier never runs on
            // this send (the early demote is pinned at the qualification
            // level by chat-state c27). The send keeps base's lowering: no raw
            // server_tool_use block is replayed.
            assert!(
                !body_has_raw_server_tool_use(&body),
                "Inactive does not replay a raw server_tool_use: {body}"
            );
        });
    });
}

fn body_has_raw_server_tool_use(body: &str) -> bool {
    fn walk(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                map.get("type").and_then(serde_json::Value::as_str) == Some("server_tool_use")
                    || map.values().any(walk)
            }
            serde_json::Value::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .is_some_and(|value| walk(&value))
        || body.contains("\"type\":\"server_tool_use\"")
        || body.contains("\"type\": \"server_tool_use\"")
}

#[test]
fn inactive_messages_discovery_does_not_send_raw_server_tool_use() {
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("inactive answer"),
            );
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >()
                    .with_name("warehouse_lookup"),
                ])
                .await,
            );
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            sampling.supports_search_tool = false;
            actor.chat_state_handle.update_sampling_config(sampling);
            let mut entry = super::support::entry_with_search_flag("test", false);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            actor.models_manager.insert_test_entry("test", entry);
            let call = xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(
                serde_json::json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_inactive",
                    "name": "tool_search_tool_bm25",
                    "input": {}
                }),
            )
            .expect("inactive discovery call");
            let result = xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(
                serde_json::json!({
                    "type": "tool_search_tool_result",
                    "tool_use_id": "srvtoolu_inactive",
                    "content": {
                        "type": "tool_search_tool_search_result",
                        "tool_references": [{"type": "tool_reference", "tool_name": "warehouse_lookup"}]
                    }
                }),
            )
            .expect("inactive discovery result");
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::Discovery { item: call })
                .await;
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::Discovery { item: result })
                .await;
            actor
                .session_turn_active
                .store(true, std::sync::atomic::Ordering::SeqCst);
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("inactive discovery prompt"))
                .await;
            let mut prepare = |_request: &mut ConversationRequest,
                               _: &xai_chat_state::RequestTransportBinding| { Ok(()) };
            let mut salvage = super::length_salvage::LengthSalvage::new(None);
            let mut sampling_totals = Default::default();
            let outcome = actor
                .process_conversation_turn_for_native_history_test(
                    "inactive-discovery",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut sampling_totals,
                    &mut prepare,
                )
                .await;
            let err = outcome
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(outcome.is_ok(), "Inactive Messages with discovery still sends: {err}");
            let body = server
                .requests()
                .into_iter()
                .filter_map(|request| serde_json::to_string(&request.body).ok())
                .find(|body| body.contains("inactive discovery prompt"))
                .unwrap_or_default();
            assert!(
                body.contains("inactive discovery prompt"),
                "Inactive Messages sent nothing: {err}"
            );
            assert!(
                !body_has_raw_server_tool_use(&body),
                "A green policy test and a proxied pass do not close D-1 or D-2. D-1 is closed only by Inactive non-Messages sends. D-2 is closed only when an admitted Messages first turn sends and the continuation still carries server_tool_use. A non-admitted Messages row sent a raw server_tool_use block: {body}"
            );
            eprintln!(
                "criterion 4: a non-admitted Messages row with discovery in history did not send a raw server_tool_use block; lowered_tool_use={}",
                body.contains("\"type\":\"tool_use\"")
            );
        });
    });
}

fn stale_history_session(
    server: &xai_grok_test_support::MockInferenceServer,
) -> impl std::future::Future<Output = NativeHistorySession> + '_ {
    async move {
        let session = NativeHistorySession::new(server).await;
        let actor = session.actor.clone();
        actor.agent.replace(
            super::support::test_agent_with_tools(vec![
                xai_grok_tools::registry::types::ToolConfig::for_tool::<
                    xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                >()
                .with_name("warehouse_lookup"),
            ])
            .await,
        );
        let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
        sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
        sampling.supports_search_tool = true;
        actor.chat_state_handle.update_sampling_config(sampling);
        let mut entry = super::support::entry_with_search_flag("test", true);
        entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
        entry.api_base_url = Some(server.url());
        entry.api_key = Some("test-key".into());
        actor.models_manager.insert_test_entry("test", entry);
        session
    }
}

async fn run_native_history_prompt(
    actor: &Arc<SessionActor>,
    prompt: &'static str,
    id: &'static str,
) -> Result<super::types::TurnOutcome, acp::Error> {
    actor
        .session_turn_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    actor
        .chat_state_handle
        .push_user_message_and_ack(ConversationItem::user(prompt))
        .await;
    let mut prepare = |_request: &mut ConversationRequest,
                       _: &xai_chat_state::RequestTransportBinding| { Ok(()) };
    let mut salvage = super::length_salvage::LengthSalvage::new(None);
    let mut sampling_totals = Default::default();
    let outcome = actor
        .process_conversation_turn_for_native_history_test(
            id,
            None,
            None,
            None,
            &mut salvage,
            &mut sampling_totals,
            &mut prepare,
        )
        .await;
    actor
        .session_turn_active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    outcome
}

#[test]
fn stale_history_race_rebuilds_from_actor_memory() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use super::switch_projection::{NativeHistoryBeforeFinalize, NATIVE_HISTORY_BEFORE_FINALIZE};
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("race sent"),
            );
            let session = stale_history_session(&server).await;
            let actor = session.actor.clone();
            let slot = std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::from([
                NativeHistoryBeforeFinalize::AppendUser("race append after seal"),
            ])));
            let outcome = NATIVE_HISTORY_BEFORE_FINALIZE
                .scope(slot, run_native_history_prompt(&actor, "race base", "stale-race"))
                .await;
            let err = outcome
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                outcome.is_ok(),
                "a history race rebuilds from actor memory and sends: {err}"
            );
            let body = server
                .requests()
                .into_iter()
                .filter_map(|request| serde_json::to_string(&request.body).ok())
                .find(|body| body.contains("race append after seal"))
                .unwrap_or_default();
            assert!(
                body.contains("race append after seal"),
                "the retry sent the actor's appended history, not the sealed snapshot: {err}"
            );
            assert!(
                !err.contains("native_history_stale_durable"),
                "a race does not reload disk: {err}"
            );
            eprintln!(
                "criterion 5: StaleHistoryRace rebuilds from actor memory and does not reload disk"
            );
        });
    });
    })
}

#[test]
fn stale_history_durable_reloads_disk_before_rebuild() {
    use super::switch_projection::{NativeHistoryBeforeFinalize, NATIVE_HISTORY_BEFORE_FINALIZE};
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("durable first"),
            );
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("durable second"),
            );
            let session = stale_history_session(&server).await;
            let actor = session.actor.clone();
            let first = run_native_history_prompt(&actor, "durable base", "stale-durable-1").await;
            let first_err = first
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                first.is_ok(),
                "the turn that writes the disk checkpoint must complete: {first_err}"
            );
            let slot = std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::from([
                NativeHistoryBeforeFinalize::DivergeCheckpoint,
            ])));
            let second = NATIVE_HISTORY_BEFORE_FINALIZE
                .scope(
                    slot,
                    run_native_history_prompt(&actor, "durable reload", "stale-durable-2"),
                )
                .await;
            let err = second
                .as_ref()
                .err()
                .map(|error| format!("{error}"))
                .unwrap_or_default();
            assert!(
                second.is_ok(),
                "a durable stale checkpoint reloads from disk before rebuild: {err}"
            );
            let sent = server.requests().into_iter().any(|request| {
                serde_json::to_string(&request.body)
                    .unwrap_or_default()
                    .contains("durable reload")
            });
            assert!(
                sent,
                "rebuilding from the diverged memory checkpoint would not send"
            );
            eprintln!(
                "criterion 5: StaleHistoryDurable reloads the disk checkpoint before rebuild"
            );
        });
    });
}

#[test]
fn stale_history_late_ack_disk_cas_reloads() {
    // C1: LateAck leaves mg behind dg while the authority digest stays Some.
    // The pre-CAS read used to skip that case, the jsonl CAS returned a plain
    // StaleHistory, and the turn died. The durable arm must reload and retry.
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        use super::switch_projection::{NativeHistoryBeforeFinalize, NATIVE_HISTORY_BEFORE_FINALIZE};
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("late ack first"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("late ack second"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                let first =
                    run_native_history_prompt(&actor, "late ack base", "stale-late-ack-1").await;
                let first_err = first
                    .as_ref()
                    .err()
                    .map(|error| format!("{error}"))
                    .unwrap_or_default();
                assert!(
                    first.is_ok(),
                    "the digest-bearing checkpoint turn must complete: {first_err}"
                );
                let slot = std::rc::Rc::new(std::cell::RefCell::new(
                    std::collections::VecDeque::from([
                        NativeHistoryBeforeFinalize::LandTimedOutWrite,
                    ]),
                ));
                let second = NATIVE_HISTORY_BEFORE_FINALIZE
                    .scope(
                        slot,
                        run_native_history_prompt(&actor, "late ack reload", "stale-late-ack-2"),
                    )
                    .await;
                let err = second
                    .as_ref()
                    .err()
                    .map(|error| format!("{error}"))
                    .unwrap_or_default();
                assert!(
                    second.is_ok(),
                    "a late ack with the authority digest still set reloads from disk and retries: {err}"
                );
                let sent = server.requests().into_iter().any(|request| {
                    serde_json::to_string(&request.body)
                        .unwrap_or_default()
                        .contains("late ack reload")
                });
                assert!(sent, "the reload must still send the turn");
            });
        });
    });
}

#[test]
fn stale_history_durable_after_two_races_reloads() {
    // C2: two race retries must not spend the durable reload. On one shared
    // counter the next durable refusal sees budget 0 and the turn is fatal.
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        use super::switch_projection::{NativeHistoryBeforeFinalize, NATIVE_HISTORY_BEFORE_FINALIZE};
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("race budget first"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("race budget second"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                let first =
                    run_native_history_prompt(&actor, "race budget base", "stale-race-budget-1")
                        .await;
                let first_err = first
                    .as_ref()
                    .err()
                    .map(|error| format!("{error}"))
                    .unwrap_or_default();
                assert!(
                    first.is_ok(),
                    "the checkpoint turn must complete: {first_err}"
                );
                let slot = std::rc::Rc::new(std::cell::RefCell::new(
                    std::collections::VecDeque::from([
                        NativeHistoryBeforeFinalize::AppendUser("race one after seal"),
                        NativeHistoryBeforeFinalize::AppendUser("race two after seal"),
                        NativeHistoryBeforeFinalize::DivergeCheckpoint,
                    ]),
                ));
                let second = NATIVE_HISTORY_BEFORE_FINALIZE
                    .scope(
                        slot,
                        run_native_history_prompt(
                            &actor,
                            "durable after races",
                            "stale-race-budget-2",
                        ),
                    )
                    .await;
                let err = second
                    .as_ref()
                    .err()
                    .map(|error| format!("{error}"))
                    .unwrap_or_default();
                assert!(
                    second.is_ok(),
                    "after two race retries a durable reload still runs: {err}"
                );
                let body = server
                    .requests()
                    .into_iter()
                    .filter_map(|request| serde_json::to_string(&request.body).ok())
                    .find(|body| body.contains("durable after races"))
                    .unwrap_or_default();
                assert!(
                    body.contains("race one after seal") && body.contains("race two after seal"),
                    "the send follows both race rebuilds and the durable reload: {body}"
                );
            });
        });
    });
}

#[test]
fn local_tool_search_guard_refuses_orphan_before_send() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    assert_ne!(NativeUnavailable::StaleHistoryRace, NativeUnavailable::StaleHistory);
    assert_ne!(
        NativeUnavailable::StaleHistoryDurable,
        NativeUnavailable::StaleHistory
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("must not be sent"),
            );
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >()
                    .with_name("warehouse_lookup"),
                ])
                .await,
            );
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            sampling.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(sampling);
            let mut entry = super::support::entry_with_search_flag("test", true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            actor.models_manager.insert_test_entry("test", entry);
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("orphan guard prompt"))
                .await;
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::tool_result(
                    "call_without_a_parent",
                    "orphan output",
                ))
                .await;
            actor
                .session_turn_active
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let mut prepare = |_request: &mut ConversationRequest,
                               _: &xai_chat_state::RequestTransportBinding| { Ok(()) };
            let mut salvage = super::length_salvage::LengthSalvage::new(None);
            let mut sampling_totals = Default::default();
            let outcome = actor
                .process_conversation_turn_for_native_history_test(
                    "orphan-guard",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut sampling_totals,
                    &mut prepare,
                )
                .await;
            actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let error = outcome.as_ref().err().expect("an orphan tool output must not be sent");
            let err = format!("{error}");
            assert_eq!(
                crate::sampling::error::error_code_from_data(error),
                Some("local_tool_search_refused"),
                "the pre-send guard refuses instead of repairing: {err}"
            );
            assert!(
                err.contains("OrphanOutput"),
                "the refusal names the orphan, and it does not repair the history: {err}"
            );
            let sent = server
                .requests()
                .into_iter()
                .any(|request| {
                    request.path == "/v1/messages"
                        && serde_json::to_string(&request.body)
                            .unwrap_or_default()
                            .contains("orphan guard prompt")
                });
            assert!(!sent, "inference did not start after the local refusal");
            eprintln!(
                "criterion 5: the local pre-send guard refuses OrphanOutput and does not send"
            );
        });
    });
    })
}

fn sampler_row(model: &str, server: &MockInferenceServer) -> xai_grok_sampler::SamplerConfig {
    xai_grok_sampler::SamplerConfig {
        base_url: server.url(),
        model: model.into(),
        api_key: Some("test-key".into()),
        api_backend: xai_grok_sampler::ApiBackend::Messages,
        max_completion_tokens: Some(4096),
        ..Default::default()
    }
}

fn install_messages_row(actor: &SessionActor, model: &str, server: &MockInferenceServer, flag: bool) {
    let mut entry = super::support::entry_with_search_flag(model, flag);
    entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
    entry.api_base_url = Some(server.url());
    entry.api_key = Some("test-key".into());
    actor.models_manager.insert_test_entry(model, entry);
}

#[test]
fn selected_row_uses_tools_for_checkpoint_switch_and_undeclared_handoff() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    use xai_grok_sampling_types::{ToolCallFunction, ToolCallResponse};
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("checkpoint turn"),
            );
            let session = stale_history_session(&server).await;
            let actor = session.actor.clone();
            assert_eq!(
                actor.current_row_native_history().await,
                NativeHistoryRequirement::Selected,
                "Messages with the search flag and a declared tool is Selected"
            );
            assert!(
                !actor.native_checkpoint_covers_history().await,
                "a Selected row with no checkpoint does not cover history"
            );
            let outcome = run_native_history_prompt(&actor, "cover the checkpoint", "cover-1").await;
            let err = outcome.as_ref().err().map(|error| format!("{error}")).unwrap_or_default();
            assert!(outcome.is_ok(), "the checkpoint turn must send: {err}");
            assert!(
                actor.native_checkpoint_covers_history().await,
                "a Selected continuation consults the native checkpoint"
            );
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.supports_search_tool = false;
            actor.chat_state_handle.update_sampling_config(sampling);
            assert_eq!(
                actor.current_row_native_history().await,
                NativeHistoryRequirement::Inactive,
                "the same tools without the search flag stay Inactive"
            );
            assert!(
                !actor.native_checkpoint_covers_history().await,
                "an Inactive row does not treat the checkpoint as cover"
            );
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(sampling);
            assert!(
                actor
                    .chat_state_handle
                    .seed_native_waiting_client("call_missing")
                    .await,
                "the checkpoint turn left a producing binding to seed"
            );
            let refused = actor
                .execute_tool_calls_with_native_recovery(
                    vec![ToolCallResponse {
                        id: "call_missing".into(),
                        kind: "function".into(),
                        function: ToolCallFunction::new("not_declared", "{}"),
                    }],
                    None,
                    None,
                )
                .await;
            let error = refused.expect_err("an undeclared native client must not run");
            assert_eq!(
                crate::sampling::error::error_code_from_data(&error),
                Some("native_bound_tool_unavailable"),
                "the Selected handoff refuses an undeclared tool: {error}"
            );

            install_messages_row(&actor, "test-next", &server, true);
            super::switch_projection::SWITCH_PROJECTION_ARM.with(|arm| arm.set(None));
            actor
                .handle_set_session_model(crate::session::SessionModelSwitch {
                    sampling_config: sampler_row("test-next", &server),
                    use_concise: false,
                    is_family_switch: false,
                    apply_prompt_override: false,
                    skip_prompt_rewrite: false,
                    auto_compact_threshold_percent: 85,
                    system_prompt_label: xai_grok_agent::DEFAULT_SYSTEM_PROMPT_LABEL.to_owned(),
                    context_window_selection: crate::session::SwitchContextWindow::Preserve,
                    supported_context_windows: Vec::new(),
                })
                .await
                .expect("switch onto a flagged Messages row");
            assert_eq!(
                super::switch_projection::SWITCH_PROJECTION_ARM.with(|arm| arm.get()),
                Some("native"),
                "the switch passes the declared tools into the Selected projection arm"
            );

            actor.agent.replace(super::support::test_agent_with_tools(vec![]).await);
            install_messages_row(&actor, "test-empty", &server, true);
            super::switch_projection::SWITCH_PROJECTION_ARM.with(|arm| arm.set(None));
            actor
                .handle_set_session_model(crate::session::SessionModelSwitch {
                    sampling_config: sampler_row("test-empty", &server),
                    use_concise: false,
                    is_family_switch: false,
                    apply_prompt_override: false,
                    skip_prompt_rewrite: false,
                    auto_compact_threshold_percent: 85,
                    system_prompt_label: xai_grok_agent::DEFAULT_SYSTEM_PROMPT_LABEL.to_owned(),
                    context_window_selection: crate::session::SwitchContextWindow::Preserve,
                    supported_context_windows: Vec::new(),
                })
                .await
                .expect("switch with an empty tool surface");
            assert_eq!(
                super::switch_projection::SWITCH_PROJECTION_ARM.with(|arm| arm.get()),
                Some("inactive"),
                "Messages with the flag and no searchable tools does not enter the native switch arm"
            );

            eprintln!(
                "criterion 5: Selected rows consult the checkpoint, the switch arm, and the undeclared-tool handoff"
            );
        });
    });
    })
}

#[test]
fn native_history_opted_in_selected_requires_valid_plan() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected,
        "K5 switches native search on"
    );
    assert_eq!(
        super::switch_projection::select_native_history(xai_grok_sampling_types::ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Selected
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("planned answer"),
            );
            server.enqueue_response(
                "/v1/messages",
                super::length_salvage_tests::messages_stop_sse("refused plan must not send"),
            );
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            // The selector is per row (5b1fcd2d): Selected needs Messages, the row's
            // search flag and a searchable surface. The shared fixture row has neither,
            // so this test makes its own row eligible instead of relying on a
            // process-wide Selected mode that no longer exists.
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >(),
                ])
                .await,
            );
            let mut row = actor.chat_state_handle.get_sampling_config().await.unwrap();
            row.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(row);
            assert_eq!(
                actor.current_row_native_history().await,
                NativeHistoryRequirement::Selected,
                "the fixture row is Selected-eligible"
            );
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("production plan prompt"))
                .await;
            actor
                .session_turn_active
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let planned = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u8>::new()));
            let record = planned.clone();
            let mut prepare = move |request: &mut ConversationRequest, _: &xai_chat_state::RequestTransportBinding| {
                let native = request.native_history.as_ref().expect("production Selected attaches a plan");
                assert!(native.plan().is_some(), "the production path built a replay plan");
                let bytes = request.encoded.as_ref().expect("finalized carrier").as_bytes().to_vec();
                assert!(
                    String::from_utf8_lossy(&bytes).contains("production plan prompt"),
                    "the plan body is the outgoing history"
                );
                *record.borrow_mut() = bytes;
                Ok(())
            };
            let mut salvage = super::length_salvage::LengthSalvage::new(None);
            let mut sampling = Default::default();
            let valid = actor
                .process_conversation_turn_for_native_history_test(
                    "k5-valid-plan",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut sampling,
                    &mut prepare,
                )
                .await;
            if let Err(err) = &valid {
                panic!("a valid plan is what gets sent: {err}");
            }
            assert_eq!(server.messages_request_count(), 1);
            let sent = server.request_bodies();
            let planned_value: serde_json::Value =
                serde_json::from_slice(&planned.borrow()).expect("plan carrier is json");
            assert_eq!(
                sent[0], planned_value,
                "the sent body is the plan carrier, not a pin fallback"
            );
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("missing plan prompt"))
                .await;
            let mut refuse = |request: &mut ConversationRequest, _: &xai_chat_state::RequestTransportBinding| {
                assert!(request.native_history.as_ref().unwrap().plan().is_some());
                request.native_history.as_mut().unwrap().invalidate_plan();
                Ok(())
            };
            let missing = actor
                .process_conversation_turn_for_native_history_test(
                    "k5-missing-plan",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut sampling,
                    &mut refuse,
                )
                .await;
            assert!(missing.is_err(), "a missing plan refuses");
            assert_eq!(
                server.messages_request_count(),
                1,
                "a missing plan does not send and does not fall back to the pin body"
            );
            actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
        });
    });
    })
}

/// kp-port-b n3: one primary Messages+sst turn. `bridge` names the session's tool-bridge
/// tools; `candidates` (when set) replaces the turn's effective tool candidates. Returns
/// what the primary turn selected and what the aux-caller derivation
/// (`current_row_native_history`, the bridge surface) says for the same row.
fn kp_port_b_n3_primary(
    bridge: Vec<&'static str>,
    candidates_from: Option<Vec<&'static str>>,
) -> (
    super::switch_projection::PrimaryNativeSelection,
    xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement,
) {
    let out = std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot = out.clone();
    super::length_salvage_tests::block_on_session(move || {
        super::length_salvage_tests::current_thread_local(async move {
            let server = MockInferenceServer::start().await.expect("mock server");
            for _ in 0..2 {
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("n3 answer"),
                );
            }
            let session = NativeHistorySession::new(&server).await;
            let actor = session.actor.clone();
            let agent_with = |names: Vec<&'static str>| async move {
                super::support::test_agent_with_tools(
                    names
                        .into_iter()
                        .map(|name| {
                            use xai_grok_tools::registry::types::ToolConfig;
                            // The real registry bridge pair, so the strip edge sees the
                            // production tools; any other name is a read_file stand-in.
                            match name {
                                "search_tool" => ToolConfig::for_tool::<
                                    xai_grok_tools::implementations::search_tool::SearchTool,
                                >(),
                                "use_tool" => ToolConfig::for_tool::<
                                    xai_grok_tools::implementations::use_tool::UseTool,
                                >(),
                                _ => ToolConfig::for_tool::<
                                    xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                                >()
                                .with_name(name),
                            }
                        })
                        .collect(),
                )
                .await
            };
            // The override list is built from real bridge definitions, then the bridge is
            // replaced, so the two surfaces differ only by the test's choice.
            let override_specs = match candidates_from {
                Some(names) => {
                    actor.agent.replace(agent_with(names).await);
                    let bridge_now = actor.agent.borrow().tool_bridge().clone();
                    let definitions = bridge_now.tool_definitions().await;
                    Some(actor.turn_base_tool_specs(&definitions))
                }
                None => None,
            };
            actor.agent.replace(agent_with(bridge).await);
            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            sampling.supports_search_tool = true;
            actor.chat_state_handle.update_sampling_config(sampling);
            let aux = actor.current_row_native_history().await;
            actor
                .chat_state_handle
                .push_user_message_and_ack(ConversationItem::user("n3 prompt"))
                .await;
            actor
                .session_turn_active
                .store(true, std::sync::atomic::Ordering::SeqCst);
            super::switch_projection::PRIMARY_NATIVE_SELECTIONS.with(|log| log.borrow_mut().clear());
            super::switch_projection::PRIMARY_CANDIDATES_OVERRIDE
                .with(|slot| *slot.borrow_mut() = override_specs);
            let mut prepare = |_: &mut ConversationRequest, _: &xai_chat_state::RequestTransportBinding| Ok(());
            let mut salvage = super::length_salvage::LengthSalvage::new(None);
            let mut sampling_totals = Default::default();
            let outcome = actor
                .process_conversation_turn_for_native_history_test(
                    "kp-port-b-n3",
                    None,
                    None,
                    None,
                    &mut salvage,
                    &mut sampling_totals,
                    &mut prepare,
                )
                .await;
            super::switch_projection::PRIMARY_CANDIDATES_OVERRIDE.with(|slot| *slot.borrow_mut() = None);
            actor
                .session_turn_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let selections =
                super::switch_projection::PRIMARY_NATIVE_SELECTIONS.with(|log| log.borrow().clone());
            println!(
                "N3 {}",
                json!({
                    "aux": format!("{aux:?}"),
                    "outcome_ok": outcome.is_ok(),
                    "selections": selections.iter().map(|s| json!({
                        "requirement": format!("{:?}", s.requirement),
                        "candidates": s.candidates,
                        "request_tools": s.request_tools,
                    })).collect::<Vec<_>>(),
                })
            );
            let first = selections.first().cloned().expect("N3_PRIMARY_BUILT_A_REQUEST");
            *slot.lock().unwrap() = Some((first, aux));
        });
    });
    let result = out.lock().unwrap().take().expect("N3_RESULT");
    result
}

/// n3 case 1: the turn's candidates are empty while the session bridge holds a tool.
/// The primary turn selects from its own candidates, so it stays Inactive, while the
/// bridge-surface derivation used by callers without a tool list says Selected.
#[test]
fn kp_port_b_n3_empty_candidates_with_nonempty_bridge_stays_inactive() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{Inactive, Selected};
    let (primary, aux) = kp_port_b_n3_primary(vec!["warehouse_lookup"], Some(vec![]));
    assert_eq!(aux, Selected, "N3A_BRIDGE_DERIVATION_SELECTED");
    assert!(primary.candidates.is_empty(), "N3A_CANDIDATES_EMPTY {primary:?}");
    assert_eq!(primary.requirement, Inactive, "N3A_PRIMARY_READS_CANDIDATES {primary:?}");
    })
}

/// n3 case 2 (the reverse): the bridge is empty while the turn's candidates hold a tool.
/// The primary turn selects Selected from its candidates; the bridge derivation is Inactive.
#[test]
fn kp_port_b_n3_nonempty_candidates_with_empty_bridge_selects() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{Inactive, Selected};
    let (primary, aux) = kp_port_b_n3_primary(vec![], Some(vec!["warehouse_lookup"]));
    assert_eq!(aux, Inactive, "N3B_BRIDGE_DERIVATION_INACTIVE");
    assert_eq!(primary.candidates, vec!["warehouse_lookup".to_owned()], "N3B_CANDIDATES {primary:?}");
    assert_eq!(primary.requirement, Selected, "N3B_PRIMARY_READS_CANDIDATES {primary:?}");
    })
}

/// n3 case 3, the strip edge: the only candidates are `search_tool` and `use_tool`.
/// The stored mode reads the post-strip surface, so the turn is Inactive and the
/// request's client tools are empty.
/// apex-harness ruling 1 (`swarm/native-playback/HANDOFF-apex-harness.md:9-32@6bdc87b`,
/// `:19,23,28`), amended by ruling 4 (`:81-90@6bdc87b`, `:87`): the pre-strip
/// Selected reading was the 964/3 defect.
#[test]
fn kp_port_b_n3_bridge_only_strip_edge_is_inactive_after_the_strip() {
    // Port the session-aware selector now, but keep production pinned to Inactive until the cutover (directive 2026-12-01; CUTOVER.md lists this test).
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive;
    let (primary, _aux) = kp_port_b_n3_primary(vec!["search_tool", "use_tool"], None);
    let mut candidates = primary.candidates.clone();
    candidates.sort();
    assert_eq!(
        candidates,
        vec!["search_tool".to_owned(), "use_tool".to_owned()],
        "N3C_CANDIDATES_ARE_THE_BRIDGE_PAIR {primary:?}"
    );
    assert_eq!(primary.requirement, Inactive, "N3C_HST_IS_POST_STRIP {primary:?}");
    assert!(
        primary.request_tools.is_empty(),
        "N3C_REQUEST_TOOLS_EMPTY_AFTER_STRIP {primary:?}"
    );
    })
}

fn kpu3_reset_counts() {
    super::switch_projection::BOUND_BUILD_COUNT.with(|count| count.set(0));
    super::switch_projection::DEFECT_LOG_COUNT.with(|count| count.set(0));
    super::switch_projection::SITE3_MODE_PAIRS.with(|pairs| pairs.borrow_mut().clear());
    super::switch_projection::PRIMARY_NATIVE_SELECTIONS.with(|log| log.borrow_mut().clear());
}

fn kpu3_builds() -> u32 {
    super::switch_projection::BOUND_BUILD_COUNT.with(|count| count.get())
}

fn kpu3_defects() -> u32 {
    super::switch_projection::DEFECT_LOG_COUNT.with(|count| count.get())
}

fn kpu3_server_discovery(query: &str) -> ConversationItem {
    ConversationItem::Discovery {
        item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(
            serde_json::json!({
                "type": "server_tool_use",
                "id": "srvtoolu_kpu3",
                "name": "tool_search_tool_regex",
                "input": {"query": query}
            }),
        )
        .expect("kpu3 server discovery"),
    }
}

fn kpu3_client_discovery(query: &str) -> ConversationItem {
    ConversationItem::Discovery {
        item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(
            serde_json::json!({
                "type": "tool_search_call",
                "id": "tsc_kpu3",
                "call_id": "call_kpu3",
                "execution": "client",
                "status": "completed",
                "arguments": {"query": query}
            }),
        )
        .expect("kpu3 client discovery"),
    }
}

async fn kpu3_bridge_only(actor: &Arc<SessionActor>) {
    actor.agent.replace(
        super::support::test_agent_with_tools(vec![
            xai_grok_tools::registry::types::ToolConfig::for_tool::<
                xai_grok_tools::implementations::search_tool::SearchTool,
            >(),
            xai_grok_tools::registry::types::ToolConfig::for_tool::<
                xai_grok_tools::implementations::use_tool::UseTool,
            >(),
        ])
        .await,
    );
}

/// t1, formal 964/3 (u3a does not take this trace; t3 takes MB_R22). An admitted
/// Messages turn runs a search. The next turn's tools are only the bridge pair.
/// Stored mode is Inactive, nothing is projected, and the turn sends.
#[test]
fn kpu3_t1_bridge_only_after_search_stores_inactive() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("search sent"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("bridge sent"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                kpu3_reset_counts();
                let first = run_native_history_prompt(&actor, "kpu3 search turn", "kpu3-t1-search").await;
                let first_err = first.as_ref().err().map(|error| format!("{error}")).unwrap_or_default();
                assert!(first.is_ok(), "the admitted search turn sends: {first_err}");
                let first_mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));
                assert_eq!(
                    first_mode,
                    Some(xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected),
                    "the search turn is Selected"
                );
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(kpu3_server_discovery("kpu3-search"))
                    .await;
                kpu3_bridge_only(&actor).await;
                kpu3_reset_counts();
                let second = run_native_history_prompt(&actor, "kpu3 bridge turn", "kpu3-t1-bridge").await;
                let err = second.as_ref().err().map(|error| format!("{error}")).unwrap_or_default();
                assert!(second.is_ok(), "bridge-only follow-up sends: {err}");
                assert_eq!(kpu3_builds(), 1, "bridge-only follow-up builds once");
                assert_eq!(kpu3_defects(), 0, "bridge-only follow-up is not a defect");
                let mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS.with(|log| {
                    log.borrow().last().map(|row| row.requirement)
                });
                assert_eq!(
                    mode,
                    Some(xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive),
                    "stored mode reads the post-strip surface"
                );
                let body = server
                    .requests()
                    .into_iter()
                    .filter_map(|request| serde_json::to_string(&request.body).ok())
                    .find(|body| body.contains("kpu3 bridge turn"))
                    .unwrap_or_default();
                assert!(body.contains("kpu3 bridge turn"), "the follow-up was sent");
                assert!(
                    !body.contains("Historical search recorded"),
                    "site 3 did not project: {body}"
                );
                assert!(!err.contains("StaleHistory") && !body.contains("StaleHistory"));
            });
        });
    });
}

/// t2, SelectedImpliesAdmitted. Forced Selected with an unadmitted bound request
/// builds once and returns the non-retried typed code.
#[test]
fn kpu3_t2_selected_unadmitted_refuses_once() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("must not send"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
                sampling.supports_search_tool = false;
                actor.chat_state_handle.update_sampling_config(sampling);
                let mut entry = super::support::entry_with_search_flag("test", false);
                entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                actor.models_manager.insert_test_entry("test", entry);
                kpu3_reset_counts();
                // Force the primary turn's stored mode to Selected over an
                // unadmitted Messages row without setting history_s3_forced(),
                // so step 3 (SelectedImpliesAdmitted) fires independently of t4.
                let outcome = super::switch_projection::FORCE_STORED_SELECTED_FOR_UNADMITTED_CHECK
                    .scope(
                        (),
                        run_native_history_prompt(&actor, "kpu3 unadmitted", "kpu3-t2"),
                    )
                    .await;
                let error = outcome.err().expect("Selected without admission refuses");
                let err = format!("{error}");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&error),
                    Some("native_history_selected_unadmitted"),
                    "{err}"
                );
                assert_eq!(kpu3_builds(), 1, "the unadmitted Selected turn builds once, not three");
                assert_eq!(kpu3_defects(), 1, "the refusal is logged as a defect");
                assert!(!err.contains("native_history_stale_race"), "{err}");
                let sent = server.requests().into_iter().any(|request| {
                    serde_json::to_string(&request.body)
                        .unwrap_or_default()
                        .contains("kpu3 unadmitted")
                });
                assert!(!sent, "the refusal does not send");
            });
        });
    });
}

/// t3, R2-2 / u3a. This is the `unadmitted_skew` MB_R22 counterexample:
/// skew rewrite -> race x2 -> fail, 3 identical builds. After the fix the
/// rewrite is `StaleHistory`, one build, no retry.
#[test]
fn kpu3_t3_post_seal_rewrite_is_stale_history_u3a() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        use super::switch_projection::{NativeHistoryBeforeFinalize, NATIVE_HISTORY_BEFORE_FINALIZE};
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("must not send"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                kpu3_reset_counts();
                let logs = MssU4DiagnosticBytes(Arc::new(std::sync::Mutex::new(Vec::new())));
                let writer = logs.clone();
                let subscriber = tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::ERROR)
                    .without_time()
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .finish();
                let log_guard = tracing::subscriber::set_default(subscriber);
                let slot = std::rc::Rc::new(std::cell::RefCell::new(std::collections::VecDeque::from([
                    NativeHistoryBeforeFinalize::RewriteRequestItems,
                    NativeHistoryBeforeFinalize::RewriteRequestItems,
                    NativeHistoryBeforeFinalize::RewriteRequestItems,
                ])));
                let outcome = NATIVE_HISTORY_BEFORE_FINALIZE
                    .scope(
                        slot,
                        run_native_history_prompt(&actor, "kpu3 skew", "kpu3-t3"),
                    )
                    .await;
                drop(log_guard);
                let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
                assert_eq!(
                    captured
                        .matches("native history defect: request items were rewritten after the sealed mapping")
                        .count(),
                    1,
                    "u3a logs the post-seal rewrite defect once: {captured}"
                );
                let error = outcome.err().expect("a post-seal rewrite refuses");
                let err = format!("{error}");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&error),
                    Some("native_history_compound_refused"),
                    "{err}"
                );
                assert!(err.contains("StaleHistory"), "{err}");
                assert!(!err.contains("StaleHistoryRace"), "{err}");
                assert!(!err.contains("native_history_stale_race"), "{err}");
                assert_eq!(kpu3_builds(), 1, "u3a refuses on the first build");
            });
        });
    });
}

/// t4, ruling 3. A mid-turn sst flip on an otherwise Selected turn refuses once.
/// The next prompt reads the new row and sends Inactive.
#[test]
fn kpu3_t4_mid_turn_sst_flip_refuses_once_then_inactive() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        use super::switch_projection::CLEAR_SST_BEFORE_BOUND_BUILD;
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("flip must not send"),
                );
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("next prompt sent"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                kpu3_reset_counts();
                let flipped = CLEAR_SST_BEFORE_BOUND_BUILD
                    .scope(
                        (),
                        run_native_history_prompt(&actor, "kpu3 flip", "kpu3-t4-flip"),
                    )
                    .await;
                let error = flipped.err().expect("the flipped turn refuses once");
                let err = format!("{error}");
                assert_eq!(
                    crate::sampling::error::error_code_from_data(&error),
                    Some("native_history_selected_unadmitted"),
                    "{err}"
                );
                assert_eq!(kpu3_builds(), 1, "the flip does not retry");
                assert_eq!(kpu3_defects(), 1, "one defect log, not one per retry");
                kpu3_reset_counts();
                let next = run_native_history_prompt(&actor, "kpu3 next", "kpu3-t4-next").await;
                let next_err = next.as_ref().err().map(|error| format!("{error}")).unwrap_or_default();
                assert!(next.is_ok(), "the next prompt sends Inactive: {next_err}");
                assert_eq!(kpu3_builds(), 1, "the next prompt builds once");
                assert_eq!(kpu3_defects(), 0, "the next prompt does not refuse");
                let mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS.with(|log| {
                    log.borrow().last().map(|row| row.requirement)
                });
                assert_eq!(
                    mode,
                    Some(xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive),
                    "the next prompt stores Inactive"
                );
            });
        });
    });
}

/// t5, ruling 4. Client-kind discovery on an admitted Messages row demotes the
/// stored mode. Site 3 takes that same Inactive branch, does not project, and
/// the send is D2.
#[test]
fn kpu3_t5_client_discovery_demotes_and_site3_matches() {
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Inactive;
        super::length_salvage_tests::block_on_session(|| {
            super::length_salvage_tests::current_thread_local(async {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                server.enqueue_response(
                    "/v1/messages",
                    super::length_salvage_tests::messages_stop_sse("demoted sent"),
                );
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(kpu3_client_discovery("kpu3-client-query"))
                    .await;
                kpu3_reset_counts();
                let outcome = run_native_history_prompt(&actor, "kpu3 demote", "kpu3-t5").await;
                let err = outcome.as_ref().err().map(|error| format!("{error}")).unwrap_or_default();
                assert!(outcome.is_ok(), "the demoted turn sends: {err}");
                assert_eq!(kpu3_builds(), 1, "the demoted turn builds once");
                let mode = super::switch_projection::PRIMARY_NATIVE_SELECTIONS.with(|log| {
                    log.borrow().last().map(|row| row.requirement)
                });
                assert_eq!(mode, Some(Inactive), "stored mode is Inactive");
                let pairs = super::switch_projection::SITE3_MODE_PAIRS.with(|pairs| pairs.borrow().clone());
                assert!(!pairs.is_empty(), "site 3 ran");
                let (stored, site3) = pairs.last().copied().unwrap();
                assert_eq!(stored, Inactive, "site 3 was given the stored mode");
                assert_eq!(site3, Inactive, "site 3 took the Inactive branch");
                assert_eq!(stored, site3, "one value");
                let body = server
                    .requests()
                    .into_iter()
                    .filter_map(|request| serde_json::to_string(&request.body).ok())
                    .find(|body| body.contains("kpu3 demote"))
                    .unwrap_or_default();
                assert!(body.contains("kpu3 demote"), "the demoted turn was sent");
                assert!(
                    body.contains("kpu3-client-query") || body.contains("[tool_search]"),
                    "D2 bytes carry the discovery: {body}"
                );
                assert!(!body.contains("tool_search_call"), "not raw client discovery: {body}");
                assert!(
                    !body.contains("Historical search recorded"),
                    "site 3 did not project: {body}"
                );
            });
        });
    });
}

/// n9 history shapes for the mode-parity test.
#[derive(Clone, Copy, Debug)]
enum Kpn9History {
    /// Client-kind discovery in history: every site demotes to Inactive (ruling 4).
    ClientDiscovery,
    /// Only the Messages bridge pair is declared: the post-strip surface is
    /// empty, so every site reads Inactive (ruling 1).
    BridgeOnly,
    /// Ruling 8 session form latch is set (`d2_sent_since_cut = true`):
    /// every site stays Inactive until compaction clears the latch.
    Latched,
    /// Admitted Messages with searchable tools and no client-kind discovery:
    /// every site reads Selected.
    Plain,
}

/// n9 (harness-lead ruling, commitcomment-213908647): every production site that
/// re-derives the native mode reads the post-strip surface, the form latch
/// (ruling 8), and the non-raw discovery demote (rulings 2 & 4), as the primary
/// turn does. One history, one admitted Messages row, row selector on:
/// primary (`turn.rs`), `current_row_native_history` (`switch_projection.rs`),
/// side call (`parent_cached_request`), compaction (`prepare_compaction_tool_surface`),
/// and the idle model switch (`handle_set_session_model`) must agree.
///
/// Note (#45 nit 5): mode parity is parity of the settled `NativeHistoryRequirement`,
/// NOT of `request.search_admission` — side calls and compaction compute
/// `SearchAdmission::for_row` before the Messages bridge strip, whereas the primary
/// turn strips `effective_tools` before `for_row`.
fn kpn9_mode_parity(shape: Kpn9History) {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
        Inactive, Selected,
    };
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        super::length_salvage_tests::block_on_session(move || {
            super::length_salvage_tests::current_thread_local(async move {
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                for _ in 0..4 {
                    server.enqueue_response(
                        "/v1/messages",
                        super::length_salvage_tests::messages_stop_sse("kpn9 sent"),
                    );
                }
                let session = stale_history_session(&server).await;
                let actor = session.actor.clone();
                match shape {
                    Kpn9History::ClientDiscovery => {
                        actor
                            .chat_state_handle
                            .push_user_message_and_ack(kpu3_client_discovery("kpn9-client-query"))
                            .await;
                    }
                    Kpn9History::BridgeOnly => kpu3_bridge_only(&actor).await,
                    Kpn9History::Latched => {
                        actor.native_form_latch.lock().d2_sent_since_cut = true;
                    }
                    Kpn9History::Plain => {}
                }
                let expected = match shape {
                    Kpn9History::ClientDiscovery
                    | Kpn9History::BridgeOnly
                    | Kpn9History::Latched => Inactive,
                    Kpn9History::Plain => Selected,
                };
                kpu3_reset_counts();

                // Primary turn.
                let _ = run_native_history_prompt(&actor, "kpn9 primary", "kpn9-primary").await;
                let primary = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().last().map(|row| row.requirement));

                // current_row_native_history (5th parity site, #45 nit 1).
                let current_row = Some(actor.current_row_native_history().await);

                // Side call: the production AuxCall shape over the same history.
                let setup = actor.prepare_side_call().await.expect("kpn9 side-call setup");
                let tools = actor.prepare_side_call_tool_specs(&setup.binding).await;
                super::switch_projection::SITE3_MODE_PAIRS.with(|pairs| pairs.borrow_mut().clear());
                let _ = actor.parent_cached_request(super::side_call::AuxCall {
                    items: actor.chat_state_handle.get_conversation().await,
                    tools,
                    hosted_tools: Vec::new(),
                    model: setup.binding.config.model.clone(),
                    supports_search_tool: setup.binding.config.supports_search_tool,
                    tool_search_variants: None,
                    reasoning_effort: setup.binding.config.reasoning_effort,
                    ultra_wire_effort: setup.binding.config.ultra_wire_effort,
                    backend: setup.binding.config.api_backend.clone(),
                    conv_id: "kpn9-aux".into(),
                    req_id: "kpn9-aux-request".into(),
                    pending_switch: None,
                    responses_dialect: None,
                });
                let side_call = super::switch_projection::SITE3_MODE_PAIRS
                    .with(|pairs| pairs.borrow().last().map(|(stored, _)| *stored));

                // Compaction tool surface.
                super::switch_projection::SITE3_MODE_PAIRS.with(|pairs| pairs.borrow_mut().clear());
                let _ = actor.prepare_compaction_tool_surface(&setup.binding).await;
                let compaction = super::switch_projection::SITE3_MODE_PAIRS
                    .with(|pairs| pairs.borrow().last().map(|(stored, _)| *stored));

                // Idle model switch onto a second admitted Messages row.
                install_messages_row(&actor, "kpn9-next", &server, true);
                super::switch_projection::SWITCH_PROJECTION_ARM.with(|arm| arm.set(None));
                let _ = actor
                    .handle_set_session_model(crate::session::SessionModelSwitch {
                        sampling_config: sampler_row("kpn9-next", &server),
                        use_concise: false,
                        is_family_switch: false,
                        apply_prompt_override: false,
                        skip_prompt_rewrite: false,
                        auto_compact_threshold_percent: 85,
                        system_prompt_label: xai_grok_agent::DEFAULT_SYSTEM_PROMPT_LABEL.to_owned(),
                        context_window_selection: crate::session::SwitchContextWindow::Preserve,
                        supported_context_windows: Vec::new(),
                    })
                    .await;
                let model_switch = super::switch_projection::SWITCH_PROJECTION_ARM
                    .with(|arm| arm.get())
                    .map(|arm| if arm == "native" { Selected } else { Inactive });

                assert_eq!(
                    [primary, current_row, side_call, compaction, model_switch],
                    [Some(expected); 5],
                    "KPN9_MODE_PARITY {shape:?}: [primary, current_row, side_call, compaction, model_switch]"
                );
                assert_eq!(kpu3_defects(), 0, "KPN9_NO_DEFECT {shape:?}: no site reached a defect path");
            });
        });
    });
}

#[test]
fn kpn9_mode_parity_client_discovery_demotes_every_site() {
    kpn9_mode_parity(Kpn9History::ClientDiscovery);
}

#[test]
fn kpn9_mode_parity_bridge_only_is_inactive_at_every_site() {
    kpn9_mode_parity(Kpn9History::BridgeOnly);
}

#[test]
fn kpn9_mode_parity_latched_is_inactive_at_every_site() {
    kpn9_mode_parity(Kpn9History::Latched);
}

#[test]
fn kpn9_mode_parity_plain_is_selected_at_every_site() {
    kpn9_mode_parity(Kpn9History::Plain);
}

include!("accepted_evidence_tests.rs");
include!("n15_reconcile_tests.rs");
include!("kp_u4_cutover_policy_tests.rs");
include!("search_mode_resume_tests.rs");

/// kp-wedge (c), formal's ruling (SpawnInstall.tla, lab@d72dc75): the spawn path's history
/// install is `replace_conversation_guarded(R)` only. Memory holds the loaded history (no
/// checkpoint yet) and the chat file is the loaded file. `on_disk` (None: the file as the session
/// wrote it) replaces the chat file before the install, to model a resumed file whose bytes are
/// not memory's encoding of it. Returns the session, the loaded history, R and the chat bytes
/// before the install.
async fn n15w_spawn_install(
    on_disk: Option<Vec<u8>>,
) -> (U5aPrimarySession, Vec<ConversationItem>, Vec<ConversationItem>, Vec<u8>) {
    let server = MockInferenceServer::start().await.unwrap();
    let session = U5aPrimarySession::new(&server).await;
    let handle = session.actor.chat_state_handle.clone();
    let loaded = handle.get_conversation().await;
    let chat_file = session.directory.path().join("chat_history.jsonl");
    if let Some(ref bytes) = on_disk {
        std::fs::write(&chat_file, bytes).unwrap();
    }
    if on_disk.is_none() && !chat_file.exists() {
        // A fresh session has no chat file yet; a resumed one has the loaded history in it.
        std::fs::write(&chat_file, n15w_bytes(&loaded)).unwrap();
    }
    let before = std::fs::read(&chat_file).unwrap_or_default();
    let mut reconciled = loaded.clone();
    reconciled.push(ConversationItem::user("spawn reconciled prefix"));
    super::spawn::install_spawned_conversation(&handle, reconciled.clone());
    let _ = handle.get_conversation().await;
    let (respond_to, flushed) = tokio::sync::oneshot::channel();
    session.chat_proxy.send(PersistenceMsg::FlushAndAck { respond_to }).unwrap();
    flushed.await.unwrap().unwrap();
    (session, loaded, reconciled, before)
}

fn n15w_spawn_local<F: std::future::Future<Output = ()>>(test: F) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(tokio::task::LocalSet::new().run_until(test));
}

fn n15w_bytes(items: &[ConversationItem]) -> Vec<u8> {
    xai_chat_state::persistence::native::history_jsonl(items).unwrap()
}

/// No native authority, the file is memory's encoding of the loaded history: the guarded plain
/// replace writes R to the chat file and memory takes it on the ack.
#[test]
fn n15w_spawn_install_writes_the_reconciled_history_without_native_authority() {
    n15w_spawn_local(async {
        let (session, loaded, reconciled, before) = n15w_spawn_install(None).await;
        assert_eq!(before, n15w_bytes(&loaded), "setup: the chat file is memory's encoding of the loaded history");
        let file = std::fs::read(session.directory.path().join("chat_history.jsonl")).unwrap_or_default();
        let memory = session.actor.chat_state_handle.get_conversation().await;
        assert_eq!(n15w_bytes(&memory), n15w_bytes(&reconciled), "memory did not take the reconciled history");
        assert_eq!(file, n15w_bytes(&reconciled), "the chat file is not the reconciled history");
    });
}

/// The wake's deferred install (formal SpawnWake v2 option 3): with no native authority it lands
/// in memory and on disk, and says so (the wake goes on only on `true`).
#[test]
fn kpw_deferred_wake_install_lands_in_memory_and_on_disk_and_says_so() {
    n15w_spawn_local(async {
        let server = MockInferenceServer::start().await.unwrap();
        let session = U5aPrimarySession::new(&server).await;
        let handle = session.actor.chat_state_handle.clone();
        let loaded = handle.get_conversation().await;
        let chat_file = session.directory.path().join("chat_history.jsonl");
        std::fs::write(&chat_file, n15w_bytes(&loaded)).unwrap();
        let mut reconciled = loaded.clone();
        reconciled.push(ConversationItem::user("wake deferred prefix"));
        assert!(super::spawn::install_deferred_spawned_conversation(&handle, reconciled.clone()).await);
        assert_eq!(n15w_bytes(&handle.get_conversation().await), n15w_bytes(&reconciled), "memory did not take the deferred install");
        assert_eq!(std::fs::read(&chat_file).unwrap(), n15w_bytes(&reconciled), "the chat file is not the installed history");
    });
}

/// Under a landed compound authority the guarded plain replace refuses, so the deferred install
/// reports `false` (the wake aborts) and memory and disk stay equal and unchanged.
#[test]
fn kpw_deferred_wake_install_refused_under_a_compound_authority_reports_false() {
    n15_local(async {
        let (fixture, on_disk, _compacted) = n15_h1_landed_compound().await;
        let mut reconciled = on_disk.clone();
        reconciled.push(ConversationItem::user("wake deferred prefix"));
        let installed = crate::session::acp_session::spawn::install_deferred_spawned_conversation(
            &fixture.session.actor.chat_state_handle,
            reconciled,
        )
        .await;
        assert!(!installed, "a refused deferred install was reported as landed");
        assert_eq!(n15_chat_bytes(&fixture), n15_jsonl(&on_disk), "the refused install rewrote the chat file");
        assert_eq!(n15_jsonl(&n15_memory(&fixture).await), n15_chat_bytes(&fixture), "memory and the chat file differ");
    });
}

// ---- kp-wedge item 1 (formal, HANDOFF-formal-kpwedge-normalize.md, ruling c_raw): resumed files
// that load normalizes. Memory holds the normalized history, the chat file holds the raw bytes
// the load read, so the guarded replace's byte compare of `before` refuses forever. Each file
// must take the spawn install, a compaction and a guarded replace. ----

#[derive(Clone, Copy, Debug)]
enum N15xOp {
    SpawnInstall,
    Compaction,
    GuardedReplace,
    /// An ordinary append (the pin stays, the canonical line follows the raw bytes).
    Append,
    /// Rewind to before the first prompt (a truncation: a whole-file write).
    RewindToFirstPrompt,
    /// Push the loaded history's last item again (memory is the loaded history once more).
    RepushLoadedLast,
}

/// Resume `legacy` as a session would (the real loader, then an actor over the session's
/// persistence), run `op` with a replacement R, and return (chat file after, memory after, R).
async fn n15x_resumed(legacy: &[u8], op: N15xOp) -> (Vec<u8>, Vec<ConversationItem>, Vec<ConversationItem>) {
    let run = n15x_resumed_ops(legacy, |_| {}, &[op]).await;
    (run.file, run.memory, run.last)
}

/// What a resumed run left behind.
struct N15xRun {
    file: Vec<u8>,
    memory: Vec<ConversationItem>,
    /// What the last op asked for (R, or memory plus the appended item).
    last: Vec<ConversationItem>,
    loaded: Vec<ConversationItem>,
    /// `chat_history.jsonl.corrupt` after the load and the ops, if any.
    quarantine: Option<Vec<u8>>,
}

/// Resume `legacy` (after `prepare` ran on the session directory) and run `ops` in order, each
/// on top of what memory then holds. Append pushes one user item; the others replace with
/// memory plus one tail item.
async fn n15x_resumed_ops(
    legacy: &[u8],
    prepare: impl FnOnce(&std::path::Path),
    ops: &[N15xOp],
) -> N15xRun {
    use crate::session::storage::StorageAdapter;
    let server = MockInferenceServer::start().await.unwrap();
    let session = U5aPrimarySession::new(&server).await;
    let info = session.actor.session_info.clone();
    let chat_file = session.directory.path().join("chat_history.jsonl");
    std::fs::write(&chat_file, legacy).unwrap();
    prepare(session.directory.path());
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        session.directory.path().to_path_buf(),
    );
    let full = adapter.load_session(&info).await.unwrap();
    let loaded = full.chat_history.clone();
    let sampling = session.actor.chat_state_handle.get_sampling_config().await.unwrap();
    let (event_tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let cancel = tokio_util::sync::CancellationToken::new();
    let restored = xai_chat_state::ChatStateActor::spawn(
        full.chat_history,
        sampling,
        Box::new(
            crate::session::chat_persistence::ChannelChatPersistence::new(
                session.persistence.tx.clone(),
            )
            .with_loaded_history_pin(full.chat_pin),
        ),
        event_tx,
        cancel.clone(),
    );
    let mut last = loaded.clone();
    for (step, op) in ops.iter().enumerate() {
        #[allow(unused_assignments)]
        let mut replacement = restored.get_conversation().await;
        let tail = if step == 0 {
            "n15x replacement tail".to_owned()
        } else {
            format!("n15x replacement tail {step}")
        };
        replacement.push(ConversationItem::user(tail.as_str()));
        match op {
            N15xOp::SpawnInstall => super::spawn::install_spawned_conversation(&restored, replacement.clone()),
            N15xOp::Compaction => restored.replace_conversation_for_compaction(replacement.clone()),
            N15xOp::GuardedReplace => restored.replace_conversation_guarded(replacement.clone()),
            N15xOp::Append => {
                restored
                    .push_user_message_and_ack(ConversationItem::user(tail.as_str()))
                    .await;
            }
            N15xOp::RewindToFirstPrompt => {
                // The loaded user item is prompt 0 once the actor counts it as a prompt.
                restored.increment_prompt_index();
                restored.truncate_to_prompt_index(0).await;
                replacement = restored.get_conversation().await;
            }
            N15xOp::RepushLoadedLast => {
                restored.push_user_message_and_ack(loaded.last().unwrap().clone()).await;
                replacement = restored.get_conversation().await;
            }
        }
        last = replacement;
        let _ = restored.get_conversation().await;
        let (respond_to, flushed) = tokio::sync::oneshot::channel();
        session.persistence.tx.send(PersistenceMsg::FlushAndAck { respond_to }).unwrap();
        flushed.await.unwrap().unwrap();
    }
    let memory = restored.get_conversation().await;
    let file = std::fs::read(&chat_file).unwrap();
    let quarantine = std::fs::read(chat_file.with_extension("jsonl.corrupt")).ok();
    cancel.cancel();
    N15xRun { file, memory, last, loaded, quarantine }
}

async fn n15x_assert_takes_every_rewrite(label: &str, legacy: &[u8]) {
    for op in [N15xOp::SpawnInstall, N15xOp::Compaction, N15xOp::GuardedReplace] {
        let (file, memory, replacement) = n15x_resumed(legacy, op).await;
        assert_eq!(
            file,
            n15w_bytes(&replacement),
            "{label}: {op:?} did not land on a resumed file that load normalizes (memory {} items)",
            memory.len()
        );
        assert_eq!(
            n15w_bytes(&memory),
            file,
            "{label}: {op:?} left memory and the chat file apart"
        );
    }
}

/// A legacy inline-reasoning file: load reconstructs a sibling Reasoning item.
#[test]
fn n15x_resumed_legacy_inline_reasoning_file_takes_every_rewrite() {
    n15w_spawn_local(async {
        let legacy = [
            r#"{"type":"system","content":"You are helpful."}"#,
            r#"{"type":"user","content":[{"type":"text","text":"cats and dogs"}]}"#,
            r#"{"type":"assistant","content":"results...","reasoning":{"text":"the results are about cats","encrypted":"enc-blob","id":"rs_legacy"},"model_id":"grok-build"}"#,
        ]
        .join("\n")
            + "\n";
        n15x_assert_takes_every_rewrite("inline reasoning", legacy.as_bytes()).await;
    });
}

/// A file with a line the loader drops (an unparseable discovery row): the loaded history has one
/// item fewer than the file has lines, and the original is quarantined.
#[test]
fn n15x_resumed_file_with_a_dropped_discovery_line_takes_every_rewrite() {
    n15w_spawn_local(async {
        let legacy = [
            r#"{"type":"system","content":"You are helpful."}"#,
            r#"{"type":"discovery","content":"torn"#,
            r#"{"type":"user","content":[{"type":"text","text":"cats and dogs"}]}"#,
        ]
        .join("\n")
            + "\n";
        n15x_assert_takes_every_rewrite("dropped discovery line", legacy.as_bytes()).await;
    });
}

/// A file an older serializer wrote: the same items with another key order and spacing. Load is
/// lossless, memory's encoding differs from the bytes.
#[test]
fn n15x_resumed_old_serializer_file_takes_every_rewrite() {
    n15w_spawn_local(async {
        let legacy = [
            r#"{"content": "You are helpful.", "type": "system"}"#,
            r#"{"content": [{"text": "cats and dogs", "type": "text"}], "type": "user"}"#,
        ]
        .join("\n")
            + "\n";
        n15x_assert_takes_every_rewrite("old serializer", legacy.as_bytes()).await;
    });
}

const N15X_OLD_SERIALIZER: &str = concat!(
    r#"{"content": "You are helpful.", "type": "system"}"#,
    "\n",
    r#"{"content": [{"text": "cats and dogs", "type": "text"}], "type": "user"}"#,
    "\n"
);

const N15X_DROPPED_LINE: &str = concat!(
    r#"{"type":"system","content":"You are helpful."}"#,
    "\n",
    r#"{"type":"discovery","content":"torn"#,
    "\n",
    r#"{"type":"user","content":[{"type":"text","text":"cats and dogs"}]}"#,
    "\n"
);

fn n15x_assert_landed(label: &str, run: &N15xRun) {
    assert_eq!(run.file, n15w_bytes(&run.last), "{label}: the last op did not land (memory {} items)", run.memory.len());
    assert_eq!(n15w_bytes(&run.memory), run.file, "{label}: memory and the chat file are apart");
}

/// c_raw arm "append keeps the pin": the file is the raw bytes plus memory's line for the
/// appended item, and every rewrite after the append still lands.
#[test]
fn n15x_resumed_file_takes_a_rewrite_after_an_append() {
    n15w_spawn_local(async {
        for op in [N15xOp::SpawnInstall, N15xOp::Compaction, N15xOp::GuardedReplace] {
            let run = n15x_resumed_ops(N15X_OLD_SERIALIZER.as_bytes(), |_| {}, &[N15xOp::Append, op]).await;
            n15x_assert_landed(&format!("append then {op:?}"), &run);
        }
    });
}

/// c_raw arm "a whole-file write clears the pin": after the first rewrite the file is memory's
/// encoding, so the second rewrite must bind that, not the bytes the load read.
#[test]
fn n15x_resumed_file_takes_a_second_rewrite_after_the_first() {
    n15w_spawn_local(async {
        for ops in [
            [N15xOp::GuardedReplace, N15xOp::Compaction],
            [N15xOp::Compaction, N15xOp::GuardedReplace],
            [N15xOp::SpawnInstall, N15xOp::GuardedReplace],
        ] {
            let run = n15x_resumed_ops(N15X_OLD_SERIALIZER.as_bytes(), |_| {}, &ops).await;
            n15x_assert_landed(&format!("{ops:?}"), &run);
        }
    });
}

/// c_raw arm "the quarantine is durable first": a lossy load copies exactly the bytes it read to
/// `.jsonl.corrupt` before any rewrite replaces them.
#[test]
fn n15x_lossy_load_quarantines_the_raw_bytes_before_a_rewrite() {
    n15w_spawn_local(async {
        let run = n15x_resumed_ops(N15X_DROPPED_LINE.as_bytes(), |_| {}, &[N15xOp::Compaction]).await;
        n15x_assert_landed("dropped line", &run);
        assert_eq!(
            run.quarantine.as_deref(),
            Some(N15X_DROPPED_LINE.as_bytes()),
            "the lossy load's bytes are not quarantined"
        );
    });
}

/// c_raw arm "no durable quarantine, no rewrite": when the quarantine copy cannot be written
/// (both quarantine names are dangling symlinks), the load hands out no pin and every rewrite
/// is refused; the file keeps the bytes the load read.
#[test]
fn n15x_lossy_load_without_a_durable_quarantine_refuses_every_rewrite() {
    n15w_spawn_local(async {
        let legacy = N15X_DROPPED_LINE.as_bytes();
        let digest = xai_chat_state::persistence::native::digest(legacy);
        for op in [N15xOp::SpawnInstall, N15xOp::Compaction, N15xOp::GuardedReplace] {
            let run = n15x_resumed_ops(
                legacy,
                |dir| {
                    let missing = dir.join("n15x-missing-target");
                    std::os::unix::fs::symlink(&missing, dir.join("chat_history.jsonl.corrupt")).unwrap();
                    std::os::unix::fs::symlink(
                        &missing,
                        dir.join(format!("chat_history.jsonl.corrupt.{}", &digest[..16])),
                    )
                    .unwrap();
                },
                &[op],
            )
            .await;
            assert_eq!(run.file, legacy, "{op:?}: a rewrite replaced a lossy load's bytes without a durable quarantine");
            assert_eq!(
                n15w_bytes(&run.memory),
                n15w_bytes(&run.loaded),
                "{op:?}: memory took R although the chat file kept the loaded bytes"
            );
        }
    });
}

/// c_raw arm "a truncation clears the pin": a rewind to before the loaded prompt rewrites the
/// whole file in memory's encoding; pushing the loaded item back makes memory the loaded history again, so a pin kept
/// across the rewind would still validate and bind bytes the file no longer holds.
#[test]
fn n15x_resumed_file_takes_a_rewrite_after_a_rewind_and_a_repush() {
    n15w_spawn_local(async {
        let legacy = N15X_OLD_SERIALIZER.as_bytes();
        let setup = n15x_resumed_ops(legacy, |_| {}, &[N15xOp::RewindToFirstPrompt, N15xOp::RepushLoadedLast]).await;
        assert_eq!(n15w_bytes(&setup.memory), n15w_bytes(&setup.loaded), "setup: memory is the loaded history again");
        assert_eq!(setup.file, n15w_bytes(&setup.loaded), "setup: the rewind rewrote the file in memory's encoding");
        assert_ne!(setup.file, legacy, "setup: the file no longer holds the loaded bytes");
        for op in [N15xOp::Compaction, N15xOp::GuardedReplace] {
            let run = n15x_resumed_ops(
                legacy,
                |_| {},
                &[N15xOp::RewindToFirstPrompt, N15xOp::RepushLoadedLast, op],
            )
            .await;
            n15x_assert_landed(&format!("rewind, repush, {op:?}"), &run);
        }
    });
}

// ---- kp-wedge class B (formal ruling, lab 677c222 HANDOFF-formal-kpwedge-bisect-ruling.md;
// spec/AnchorRoute.tla FreshLandsCompound): one deterministic outcome per leg. ----

fn kpw_item_digest(item: &ConversationItem) -> String {
    xai_chat_state::persistence::native::history_boundary(std::slice::from_ref(item)).unwrap().digest
}

/// A rewrite over a fresh anchored checkpoint landed as the first compound: generation + 1, a
/// compound authority record, the new checkpoint describes `actual` and the old one does not,
/// every active link points at an item of `actual` with that item's digest, and every old link
/// whose item is gone from `actual` (rewritten or stripped; a strip shifts the indices after it,
/// so items are matched by digest) is now SourceOnly. The invalidated links are derived from the
/// two histories, not pinned.
fn kpw_assert_first_compound(
    label: &str,
    native_dir: &std::path::Path,
    old: &xai_chat_state::persistence::native::NativeCheckpoint,
    before: &[ConversationItem],
    actual: &[ConversationItem],
    live: &xai_chat_state::persistence::native::NativeCheckpoint,
) {
    assert_eq!(live.record.generation, old.record.generation + 1, "{label}: not the next generation");
    let head: Value = serde_json::from_slice(&std::fs::read(native_dir.join("authority.json")).unwrap()).unwrap();
    assert_eq!(head["record_kind"], "native_compound_commit", "{label}: the head is not a compound record");
    assert!(live.matches_history(actual).is_ok(), "{label}: the new checkpoint does not describe the history");
    assert!(old.matches_history(actual).is_err(), "{label}: the old checkpoint still describes the history");
    let kept: std::collections::HashSet<String> = actual.iter().map(kpw_item_digest).collect();
    for link in &live.active.view_links {
        let index = link.view_item.unwrap() as usize;
        assert_eq!(link.view_digest, actual.get(index).map(kpw_item_digest), "{label}: a stale link digest at {index}");
    }
    let gone = old
        .active
        .view_links
        .iter()
        .filter(|link| {
            let digest = before.get(link.view_item.unwrap() as usize).map(kpw_item_digest);
            assert_eq!(link.view_digest, digest, "{label}: setup: an old link does not describe `before`");
            !digest.is_some_and(|digest| kept.contains(&digest))
        })
        .count();
    assert!(gone > 0, "{label}: setup: the rewrite changed no linked item");
    let source_only = |checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint| {
        checkpoint.ledger.accounting.iter().filter(|row| row.role == "SourceOnly").count()
    };
    assert_eq!(source_only(live), source_only(old) + gone, "{label}: the rewritten response's rows are not SourceOnly");
    assert_eq!(live.active.view_links.len(), old.active.view_links.len() - gone, "{label}: active links");
}

include!("selected_large_catalog_tests.rs");

#[path = "selected_self_reference_tests.rs"]
pub(super) mod selected_self_reference_tests;

fn kpu5_assert_three_rows_two_turns(expect_messages_selected: bool) {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    use xai_grok_sampling_types::ApiBackend;
    super::length_salvage_tests::block_on_session(move || {
        super::length_salvage_tests::current_thread_local(async move {
            for (backend, path, reply_text, id1, id2, prompt1, prompt2) in [
                (
                    ApiBackend::Responses,
                    "/v1/responses",
                    "resp ok",
                    "kpu5-resp-t1",
                    "kpu5-resp-t2",
                    "kpu5 responses turn 1",
                    "kpu5 responses turn 2",
                ),
                (
                    ApiBackend::ChatCompletions,
                    "/v1/chat/completions",
                    "cc ok",
                    "kpu5-cc-t1",
                    "kpu5-cc-t2",
                    "kpu5 chat completions turn 1",
                    "kpu5 chat completions turn 2",
                ),
                (
                    ApiBackend::Messages,
                    "/v1/messages",
                    "msgs ok",
                    "kpu5-msgs-t1",
                    "kpu5-msgs-t2",
                    "kpu5 messages turn 1",
                    "kpu5 messages turn 2",
                ),
            ] {
                super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow_mut().clear());
                let server = xai_grok_test_support::MockInferenceServer::start()
                    .await
                    .expect("mock server");
                for _ in 0..2 {
                    let response = match backend {
                        ApiBackend::Responses => xai_grok_test_support::ScriptedResponse::sse(
                            xai_grok_test_support::sse::responses_api_script_exact(
                                reply_text,
                                "test",
                            ),
                        ),
                        ApiBackend::ChatCompletions => {
                            xai_grok_test_support::ScriptedResponse::sse(
                                xai_grok_test_support::sse::chat_completion_script_exact(
                                    reply_text,
                                    "test",
                                ),
                            )
                        }
                        ApiBackend::Messages => {
                            super::length_salvage_tests::messages_stop_sse(reply_text)
                        }
                        other => unreachable!("unexpected backend in kpu5 test: {other:?}"),
                    };
                    server.enqueue_response(path, response);
                }
                let session = NativeHistorySession::new(&server).await;
                let actor = session.actor.clone();
                actor.agent.replace(
                    super::support::test_agent_with_tools(vec![
                        xai_grok_tools::registry::types::ToolConfig::for_tool::<
                            xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                        >()
                        .with_name("warehouse_lookup"),
                    ])
                    .await,
                );
                let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
                sampling.api_backend = backend.clone();
                sampling.supports_search_tool = true;
                actor.chat_state_handle.update_sampling_config(sampling);
                let mut entry = super::support::entry_with_search_flag("test", true);
                entry.info.api_backend = backend.clone();
                entry.api_base_url = Some(server.url());
                entry.api_key = Some("test-key".into());
                actor.models_manager.insert_test_entry("test", entry);

                for (turn_idx, (prompt, id)) in
                    [(prompt1, id1), (prompt2, id2)].into_iter().enumerate()
                {
                    let outcome = run_native_history_prompt(&actor, prompt, id).await;
                    let err = outcome
                        .as_ref()
                        .err()
                        .map(|error| format!("{error}"))
                        .unwrap_or_default();
                    for refusal_code in [
                        "native_history_wire_staged",
                        "native_history_plan_refused",
                        "InvalidDeclarations",
                        "native_history_selected_unadmitted",
                        "native_history_compound_refused",
                    ] {
                        assert!(
                            !err.contains(refusal_code),
                            "{path} turn {} refused with {refusal_code}: {err}",
                            turn_idx + 1
                        );
                    }
                    assert!(
                        outcome.is_ok(),
                        "{path} turn {} must complete without error: {err}",
                        turn_idx + 1
                    );
                }

                let sent: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter(|request| request.path == path)
                    .collect();
                assert_eq!(sent.len(), 2, "{path} must send both turns");

                let selections = super::switch_projection::PRIMARY_NATIVE_SELECTIONS
                    .with(|log| log.borrow().clone());
                assert_eq!(
                    selections.len(),
                    2,
                    "{path} must record 2 primary native selections"
                );
                let expected_requirement = if backend == ApiBackend::Messages
                    && expect_messages_selected
                {
                    NativeHistoryRequirement::Selected
                } else {
                    NativeHistoryRequirement::Inactive
                };
                for (turn_idx, selection) in selections.iter().enumerate() {
                    assert_eq!(
                        selection.requirement,
                        expected_requirement,
                        "{path} turn {} requirement mismatch",
                        turn_idx + 1
                    );
                }

                let body1 = serde_json::to_string(&sent[0].body).unwrap_or_default();
                let body2 = serde_json::to_string(&sent[1].body).unwrap_or_default();
                if backend == ApiBackend::Messages {
                    assert!(
                        body1.contains("tool_search_tool_") && body2.contains("tool_search_tool_"),
                        "{path} must include tool_search_tool_ on both turns: t1={body1} t2={body2}"
                    );
                } else {
                    assert!(
                        !body1.contains("tool_search_tool_") && !body2.contains("tool_search_tool_"),
                        "{path} must not include tool_search_tool_: t1={body1} t2={body2}"
                    );
                }
                assert!(
                    body1.contains(prompt1),
                    "{path} turn 1 body must contain turn 1 prompt: {body1}"
                );
                assert!(
                    body2.contains(prompt1) && body2.contains(reply_text) && body2.contains(prompt2),
                    "{path} turn 2 body must carry turn 1 prompt + reply + turn 2 prompt: {body2}"
                );
            }
        });
    });
}

#[test]
fn kpu5_three_rows_two_turns_production_pin_unrefused() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    use xai_grok_sampling_types::ApiBackend;
    assert_eq!(
        super::switch_projection::select_native_history(ApiBackend::Messages, true, true),
        NativeHistoryRequirement::Inactive
    );
    kpu5_assert_three_rows_two_turns(false);
}

#[test]
fn kpu5_three_rows_two_turns_row_selector_override_unrefused() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    use xai_grok_sampling_types::ApiBackend;
    crate::session::acp_session::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), || {
        assert_eq!(
            super::switch_projection::select_native_history(ApiBackend::Messages, true, true),
            NativeHistoryRequirement::Selected
        );
        assert_eq!(
            super::switch_projection::select_native_history(ApiBackend::Responses, true, true),
            NativeHistoryRequirement::Inactive
        );
        assert_eq!(
            super::switch_projection::select_native_history(
                ApiBackend::ChatCompletions,
                true,
                true
            ),
            NativeHistoryRequirement::Inactive
        );
        kpu5_assert_three_rows_two_turns(true);
    });
}

#[test]
fn codex_server_eligible_row_drops_129_char_mcp_member_from_wire_and_notices_once() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
    use xai_grok_sampling_types::{ApiBackend, ResponsesReplayDialect, SearchAdmission, ToolSearchMode};
    assert_eq!(
        super::switch_projection::select_native_history(ApiBackend::Responses, true, true),
        NativeHistoryRequirement::Inactive,
        "production selector stays pinned Inactive without ROW_SELECTOR_OPT_IN"
    );
    super::length_salvage_tests::block_on_session(|| {
        super::length_salvage_tests::current_thread_local(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            for _ in 0..2 {
                server.enqueue_response(
                    "/v1/responses",
                    ScriptedResponse::sse(xai_grok_test_support::sse::responses_api_script_exact(
                        "resp ok",
                        "test",
                    )),
                );
            }
            let (session, mut chat_event_rx) =
                NativeHistorySession::new_with_chat_events(&server).await;
            let actor = session.actor.clone();
            actor.mcp_state.lock().await.finish_init();
            actor.mcp_state.lock().await.complete_init();
            actor.agent.replace(
                super::support::test_agent_with_tools(vec![
                    xai_grok_tools::registry::types::ToolConfig::for_tool::<
                        xai_grok_tools::implementations::grok_build::read_file::ReadFileTool,
                    >()
                    .with_name("warehouse_lookup"),
                ])
                .await,
            );
            let over_tool = "c".repeat(121);
            let over_name = format!("crm__{over_tool}");
            assert_eq!(
                xai_grok_sampling_types::hosted_mcp_combined_len("crm", &over_tool),
                129
            );
            let over_name_static: &'static str =
                Box::leak(over_name.clone().into_boxed_str());
            let mcp_schema = json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
                "additionalProperties": false
            });
            for (tool_key, static_name) in [
                ("crm__list", "crm__list"),
                (over_name.as_str(), over_name_static),
            ] {
                actor
                    .agent
                    .borrow()
                    .tool_bridge()
                    .register_mcp_tools(
                        tool_key.into(),
                        U5aClientTool {
                            name: static_name,
                            kind: xai_grok_tools::types::tool::ToolKind::Other,
                            executions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        },
                        Some(mcp_schema.clone()),
                    )
                    .expect("register mcp tool");
            }

            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.api_backend = ApiBackend::Responses;
            sampling.tool_search = ToolSearchMode::Server;
            sampling.responses_dialect = Some(ResponsesReplayDialect::Codex);
            sampling.supports_search_tool = true;
            assert!(sampling.mcp_namespace_defer_eligible());
            actor.chat_state_handle.update_sampling_config(sampling);

            let mut entry = super::support::entry_with_search_flag("test", true);
            entry.info.api_backend = ApiBackend::Responses;
            entry.info.tool_search = ToolSearchMode::Server;
            entry.info.model_family = Some("codex".into());
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            actor.models_manager.insert_test_entry("test", entry);

            let mut drop_notices = Vec::new();
            for (turn_idx, (prompt, req_id)) in [
                ("codex server turn 1", "apex-c-turn-1"),
                ("codex server turn 2", "apex-c-turn-2"),
            ]
            .into_iter()
            .enumerate()
            {
                actor
                    .session_turn_active
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                actor
                    .chat_state_handle
                    .push_user_message_and_ack(ConversationItem::user(prompt))
                    .await;
                let mut prepare = |request: &mut ConversationRequest,
                                   binding: &xai_chat_state::RequestTransportBinding| {
                    assert!(
                        binding.config.mcp_namespace_defer_eligible(),
                        "turn {} binding must be Codex+Server eligible",
                        turn_idx + 1
                    );
                    assert!(
                        request.search_admission.is_some_and(SearchAdmission::admitted),
                        "turn {} request must be search-admitted",
                        turn_idx + 1
                    );
                    assert!(
                        request.tools.iter().all(|tool| tool.name != over_name),
                        "turn {} over-budget 129-char MCP member must stay absent from request.tools",
                        turn_idx + 1
                    );
                    assert!(
                        request.tools.iter().any(|tool| {
                            tool.name == "crm__list"
                                && tool.namespace.as_deref() == Some("mcp__crm")
                        }),
                        "turn {} kept MCP member crm__list must keep typed mcp__crm namespace",
                        turn_idx + 1
                    );
                    Ok(())
                };
                let mut salvage = super::length_salvage::LengthSalvage::new(None);
                let mut sampling_totals = Default::default();
                let outcome = actor
                    .process_conversation_turn_for_native_history_test(
                        req_id,
                        None,
                        None,
                        None,
                        &mut salvage,
                        &mut sampling_totals,
                        &mut prepare,
                    )
                    .await;
                actor
                    .session_turn_active
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                assert!(
                    outcome.is_ok(),
                    "turn {} failed: {:?}",
                    turn_idx + 1,
                    outcome.err()
                );

                let mut turn_notices = Vec::new();
                while let Ok(event) = chat_event_rx.try_recv() {
                    if let xai_chat_state::ChatStateEvent::McpToolRegistrationFailed {
                        server_name,
                        tool_name,
                        error,
                    } = event
                    {
                        turn_notices.push((server_name, tool_name, error));
                    }
                }
                if turn_idx == 0 {
                    assert_eq!(
                        turn_notices.len(),
                        1,
                        "turn 1 must emit exactly one drop notice: {turn_notices:?}"
                    );
                    assert_eq!(turn_notices[0].0, "crm");
                    assert_eq!(turn_notices[0].1, over_tool);
                    assert!(
                        turn_notices[0].2.contains("129 > 128"),
                        "unexpected drop reason: {}",
                        turn_notices[0].2
                    );
                } else {
                    assert!(
                        turn_notices.is_empty(),
                        "turn 2 in the same catalog generation must emit 0 new drop notices: {turn_notices:?}"
                    );
                }
                drop_notices.extend(turn_notices);
            }
            assert_eq!(drop_notices.len(), 1);

            let sent: Vec<_> = server
                .requests()
                .into_iter()
                .filter(|request| request.path == "/v1/responses")
                .collect();
            assert_eq!(sent.len(), 2, "expected 2 /v1/responses requests");

            for (turn_idx, request) in sent.iter().enumerate() {
                let body = request.body.as_ref().expect("wire body");
                let tools = body["tools"]
                    .as_array()
                    .expect("wire body must carry tools array");
                assert!(
                    tools
                        .iter()
                        .any(|tool| tool.get("type").and_then(Value::as_str) == Some("tool_search")),
                    "turn {} wire tools must declare {{\"type\": \"tool_search\"}}: {tools:?}",
                    turn_idx + 1
                );
                assert!(
                    tools.iter().all(|tool| {
                        let top_hit = tool
                            .get("name")
                            .and_then(Value::as_str)
                            .is_some_and(|name| name == over_name || name == over_tool);
                        let nested_hit = tool
                            .get("tools")
                            .and_then(Value::as_array)
                            .is_some_and(|members| {
                                members.iter().any(|member| {
                                    member
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .is_some_and(|name| name == over_name || name == over_tool)
                                })
                            });
                        !top_hit && !nested_hit
                    }),
                    "turn {} wire tools must omit 129-char MCP member: {tools:?}",
                    turn_idx + 1
                );
                let serialized = serde_json::to_string(body).unwrap();
                assert!(
                    !serialized.contains(&over_tool) && !serialized.contains(&over_name),
                    "turn {} serialized body must not contain 129-char MCP member: {serialized}",
                    turn_idx + 1
                );
                let crm_ns = tools
                    .iter()
                    .find(|tool| {
                        tool.get("type").and_then(Value::as_str) == Some("namespace")
                            && tool.get("name").and_then(Value::as_str) == Some("mcp__crm")
                    })
                    .unwrap_or_else(|| {
                        panic!("turn {} missing typed namespace mcp__crm: {tools:?}", turn_idx + 1)
                    });
                let ns_members = crm_ns["tools"]
                    .as_array()
                    .expect("mcp__crm namespace must contain tools array");
                assert!(
                    ns_members.iter().any(|member| {
                        member.get("name").and_then(Value::as_str) == Some("list")
                            && member.get("defer_loading").and_then(Value::as_bool) == Some(true)
                    }),
                    "turn {} mcp__crm namespace missing deferred member `list`: {ns_members:?}",
                    turn_idx + 1
                );
                assert!(
                    tools.iter().all(|tool| {
                        !matches!(
                            tool.get("name").and_then(Value::as_str),
                            Some("search_tool" | "use_tool")
                        )
                    }),
                    "turn {} bridge search_tool/use_tool must be withheld: {tools:?}",
                    turn_idx + 1
                );
            }
        });
    });
}

#[cfg(test)]
pub(crate) mod pull_latch_helpers {
    use super::*;

    pub(crate) struct PullTestSession {
        inner: NativeHistorySession,
    }

    impl PullTestSession {
        pub(crate) async fn new_stale(server: &MockInferenceServer) -> Self {
            Self {
                inner: stale_history_session(server).await,
            }
        }

        /// Resumes from an arbitrary hydrated directory using the exact
        /// `NativeHistorySession::resume` code path (`open` with `ExplicitSessionOpen::Wake`
        /// and `NativeFormLatch::resolve_initial`), then installs a `ConversationItem::System`
        /// head if absent (matching `spawn.rs:1552-1560`, since `rebuild_chat_history` never
        /// emits `System`, which `kpu4_run_compact_ok` requires at `compaction.rs:2020`).
        pub(crate) async fn resume_from_dir(
            server: &MockInferenceServer,
            dir: tempfile::TempDir,
            info: crate::session::info::Info,
        ) -> Self {
            let inner =
                NativeHistorySession::open(server, 0, NativeAckPolicy::Pass, Some((dir, info)))
                    .await;
            let mut conversation = inner.actor.chat_state_handle.get_conversation().await;
            if !matches!(conversation.first(), Some(ConversationItem::System(_))) {
                conversation.insert(0, ConversationItem::system("f2b resumed system prompt"));
                assert!(
                    inner
                        .actor
                        .chat_state_handle
                        .replace_conversation_guarded_acked(conversation)
                        .await,
                    "resumed pulled session must install System head"
                );
                inner.actor.native_form_latch.lock().shift_for_insert(0);
            }
            kpu4_restore_searchable_tools(&inner.actor).await;
            kpu4_configure_messages_row(&inner.actor, server, "test").await;
            Self { inner }
        }

        pub(crate) fn actor(&self) -> &Arc<SessionActor> {
            &self.inner.actor
        }

        pub(crate) fn dir_path(&self) -> &std::path::Path {
            self.inner.directory.path()
        }

        pub(crate) async fn flush_persistence(&self) {
            kpu4_flush_persistence(&self.inner).await;
        }
    }

    pub(crate) fn with_row_selector_opt_in(f: impl FnOnce()) {
        super::super::switch_projection::ROW_SELECTOR_OPT_IN.sync_scope((), f);
    }

    pub(crate) fn block_on_session(f: impl FnOnce() + Send + 'static) {
        super::super::length_salvage_tests::block_on_session(f);
    }

    pub(crate) fn current_thread_local<F: std::future::Future<Output = ()> + 'static>(f: F) {
        super::super::length_salvage_tests::current_thread_local(f);
    }

    /// Like `current_thread_local`, but names the runtime's threads so a seam read from its blocking pool panics (persistence::assert_seam_read_on_guard_thread).
    pub(crate) fn guarded_current_thread_local<F: std::future::Future<Output = ()> + 'static>(
        f: F,
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .thread_name(crate::session::persistence::TEST_GUARDED_RUNTIME_THREAD_NAME)
            .enable_all()
            .build()
            .expect("guarded test runtime");
        tokio::task::LocalSet::new().block_on(&rt, f);
    }

    /// Fails the test if a C3 test leaks into the real grok home: on drop, compares `agent_id` and every
    /// `sessions/*/kpu4-c3*` entry (size and mtime) against the snapshot taken at arm time.
    /// Only those paths are watched, so concurrent tests writing their own files cannot trip it.
    pub(crate) struct RealHomeCanary {
        root: std::path::PathBuf,
        before:
            std::collections::BTreeMap<std::path::PathBuf, (u64, Option<std::time::SystemTime>)>,
    }

    impl RealHomeCanary {
        pub(crate) fn arm() -> Self {
            let root = crate::util::grok_home::grok_home();
            let before = Self::snapshot(&root);
            Self { root, before }
        }

        fn snapshot(
            root: &std::path::Path,
        ) -> std::collections::BTreeMap<std::path::PathBuf, (u64, Option<std::time::SystemTime>)>
        {
            fn record(
                path: &std::path::Path,
                out: &mut std::collections::BTreeMap<
                    std::path::PathBuf,
                    (u64, Option<std::time::SystemTime>),
                >,
            ) {
                let Ok(meta) = std::fs::symlink_metadata(path) else {
                    return;
                };
                out.insert(path.to_path_buf(), (meta.len(), meta.modified().ok()));
                if meta.is_dir()
                    && let Ok(entries) = std::fs::read_dir(path)
                {
                    for entry in entries.flatten() {
                        record(&entry.path(), out);
                    }
                }
            }
            let mut out = std::collections::BTreeMap::new();
            record(&root.join("agent_id"), &mut out);
            if let Ok(buckets) = std::fs::read_dir(root.join("sessions")) {
                for bucket in buckets.flatten() {
                    let Ok(entries) = std::fs::read_dir(bucket.path()) else {
                        continue;
                    };
                    for entry in entries.flatten() {
                        if entry.file_name().to_string_lossy().starts_with("kpu4-c3") {
                            record(&entry.path(), &mut out);
                        }
                    }
                }
            }
            out
        }
    }

    impl Drop for RealHomeCanary {
        fn drop(&mut self) {
            if std::thread::panicking() {
                return;
            }
            let after = Self::snapshot(&self.root);
            let changed: Vec<String> = self
                .before
                .keys()
                .chain(after.keys())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .filter(|path| self.before.get(*path) != after.get(*path))
                .map(|path| path.display().to_string())
                .collect();
            assert!(
                changed.is_empty(),
                "REAL_HOME_CANARY: the test changed the real grok home: {changed:?}"
            );
        }
    }

    pub(crate) fn messages_discovery_pair_sse(text: &str) -> ScriptedResponse {
        super::messages_discovery_pair_sse(text)
    }

    pub(crate) fn messages_stop_sse(text: &str) -> ScriptedResponse {
        super::super::length_salvage_tests::messages_stop_sse(text)
    }

    pub(crate) async fn run_prompt(
        actor: &Arc<SessionActor>,
        prompt: &'static str,
        id: &'static str,
    ) -> Result<super::super::types::TurnOutcome, acp::Error> {
        run_native_history_prompt(actor, prompt, id).await
    }

    pub(crate) fn assert_turn_ok(
        outcome: &Result<super::super::types::TurnOutcome, acp::Error>,
        label: &str,
    ) {
        kpu4_assert_ok(outcome, label);
    }

    pub(crate) async fn switch_to_backend(
        actor: &Arc<SessionActor>,
        model: &str,
        backend: xai_grok_sampling_types::ApiBackend,
        supports_search_tool: bool,
        server_url: &str,
    ) {
        let mut entry = super::super::support::entry_with_search_flag(model, supports_search_tool);
        entry.info.api_backend = backend.clone();
        entry.api_base_url = Some(server_url.to_owned());
        entry.api_key = Some("test-key".into());
        actor.models_manager.insert_test_entry(model, entry);

        let cfg = xai_grok_sampler::SamplerConfig {
            model: model.to_owned(),
            api_backend: backend,
            base_url: server_url.to_owned(),
            api_key: Some("test-key".into()),
            max_completion_tokens: Some(4096),
            max_retries: Some(0),
            ..Default::default()
        };
        actor
            .handle_set_session_model(super::super::support::test_model_switch(cfg))
            .await
            .expect("model switch");
    }

    pub(crate) async fn set_bridge_only(actor: &Arc<SessionActor>) {
        kpu3_bridge_only(actor).await;
    }

    pub(crate) async fn restore_searchable_tools(actor: &Arc<SessionActor>) {
        kpu4_restore_searchable_tools(actor).await;
    }

    pub(crate) fn reset_selection_counts() {
        kpu3_reset_counts();
    }

    pub(crate) fn last_primary_requirement()
    -> Option<xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement>
    {
        super::super::switch_projection::PRIMARY_NATIVE_SELECTIONS
            .with(|log| log.borrow().last().map(|row| row.requirement))
    }

    pub(crate) async fn run_compact_ok(actor: &Arc<SessionActor>, server: &MockInferenceServer) {
        kpu4_run_compact_ok(actor, server).await;
    }

    pub(crate) fn writeback_test_auth_manager(
        auth_dir: &std::path::Path,
    ) -> Arc<xai_grok_login::AuthManager> {
        let mgr = xai_grok_login::AuthManager::new(
            auth_dir,
            xai_grok_login::GrokComConfig::default(),
        );
        mgr.hot_swap(xai_grok_login::GrokAuth {
            key: "writeback-test-token".into(),
            user_id: "user-1".into(),
            email: None,
            coding_data_retention_opt_out: false,
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..xai_grok_login::GrokAuth::default()
        });
        Arc::new(mgr)
    }

    pub(crate) struct WritebackPullTestSession {
        landed_info: crate::session::info::Info,
        actor: Option<Arc<SessionActor>>,
        persistence: Option<crate::session::persistence::PersistenceHandle>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
        _models: tempfile::TempDir,
    }

    impl Drop for WritebackPullTestSession {
        fn drop(&mut self) {
            for task in &self.tasks {
                task.abort();
            }
        }
    }

    impl WritebackPullTestSession {
        fn session_deps(
            auth_manager: Arc<xai_grok_login::AuthManager>,
        ) -> crate::session::persistence::SessionDeps {
            crate::session::persistence::SessionDeps {
                sampling_client: crate::sampling::Client::new(
                    xai_grok_sampler::SamplerConfig::default(),
                )
                .unwrap(),
                storage_mode: crate::config::StorageMode::Writeback,
                auth_manager: Some(auth_manager),
                relay_sync: None,
                gateway: None,
                session_summary_model: "test".into(),
                registry_title_sync: None,
                search_index: crate::session::storage::search::SharedSearchIndex::never_indexed(),
                session_kind: None,
            }
        }

        #[allow(clippy::too_many_arguments)]
        async fn build_from_persistence(
            server: &MockInferenceServer,
            auth_manager: Arc<xai_grok_login::AuthManager>,
            info: crate::session::info::Info,
            persistence: crate::session::persistence::PersistenceHandle,
            history: Vec<ConversationItem>,
            resumed_latch: crate::session::persistence::NativeFormLatch,
            resumed_prefix_len: Option<usize>,
            is_resumed: bool,
            ensure_system_head: bool,
        ) -> Self {
            let landed_info = info.clone();
            let config = xai_grok_sampler::SamplerConfig {
                base_url: server.url(),
                model: "test".into(),
                api_key: Some("test-key".into()),
                api_backend: xai_grok_sampler::ApiBackend::Messages,
                max_completion_tokens: Some(4096),
                max_retries: Some(0),
                ..Default::default()
            };
            let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let gateway_task = tokio::task::spawn_local(async move {
                while let Some(message) = gateway_rx.recv().await {
                    if let xai_acp_lib::AcpClientMessage::SessionNotification(args) = message {
                        let _ = args.response_tx.send(Ok(()));
                    }
                }
            });
            let (mut actor, mut event_rx) = create_test_actor_with_chat_persistence(
                0,
                256_000,
                85,
                gateway_tx,
                persistence.tx.clone(),
                Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                    persistence.tx.clone(),
                )),
            )
            .await;
            if is_resumed {
                let chat_config = actor.chat_state_handle.get_sampling_config().await.unwrap();
                let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
                actor.chat_state_handle = xai_chat_state::ChatStateActor::spawn(
                    history,
                    chat_config,
                    Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(
                        persistence.tx.clone(),
                    )),
                    events,
                    tokio_util::sync::CancellationToken::new(),
                );
            }
            actor.session_info = info;
            actor.auth_manager = Some(auth_manager);
            *actor.native_form_latch.lock() = resumed_latch;
            if let Some(prefix_len) = resumed_prefix_len {
                actor.startup_hints.inherited_prefix_len = Some(prefix_len);
            }
            actor.max_retries = 0;
            actor.transient_retry_enabled = false;
            actor.memory.flush_config.enabled = false;
            actor.memory.dream_config.enabled = false;
            actor.memory.save_on_end = false;

            let (manager, models) = manager_with_entries();
            let mut entry = entry_with_search_flag("test", true);
            entry.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            entry.api_base_url = Some(server.url());
            entry.api_key = Some("test-key".into());
            manager.insert_test_entry("test", entry);
            manager.set_current_model_id(acp::ModelId::new("test"));
            actor.models_manager = manager;

            let mut sampling = actor.chat_state_handle.get_sampling_config().await.unwrap();
            sampling.base_url = server.url();
            sampling.model = "test".into();
            sampling.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
            sampling.supports_search_tool = true;
            sampling.max_completion_tokens = Some(4096);
            sampling.max_retries = Some(0);
            actor.chat_state_handle.update_sampling_config(sampling);
            let mut credentials = actor.chat_state_handle.get_credentials().await;
            credentials.api_key = Some("test-key".into());
            actor.chat_state_handle.update_credentials(credentials);

            let (sampler_tx, mut sampler_rx) = tokio::sync::mpsc::unbounded_channel();
            actor.sampler_handle = xai_grok_sampler::SamplerActor::spawn(
                config,
                xai_grok_sampler::RetryPolicy {
                    max_retries: 0,
                    ..Default::default()
                },
                sampler_tx,
            );
            let actor = Arc::new(actor);
            let sampler_actor = actor.clone();
            let sampler_task = tokio::task::spawn_local(async move {
                while let Some(event) = sampler_rx.recv().await {
                    sampler_actor.handle_sampling_event(event).await;
                }
            });
            let event_actor = actor.clone();
            let event_task = tokio::task::spawn_local(async move {
                let mut replay_buffer = crate::agent::update_chunk_merge::ReplayBuffer::new(
                    event_actor.buffering_settings.clone(),
                );
                while let Some(event) = event_rx.recv().await {
                    match event {
                        SessionEvent::Notification(notification) => {
                            if let Some((first, second)) = replay_buffer.consume_chunk(notification)
                            {
                                event_actor.emit_buffered(first).await;
                                if let Some(second) = second {
                                    event_actor.emit_buffered(second).await;
                                }
                            }
                        }
                        SessionEvent::FlushReplay { respond_to } => {
                            if let Some(notification) = replay_buffer.flush() {
                                event_actor.emit_buffered(notification).await;
                            }
                            if let Some(tx) = respond_to {
                                let _ = tx.send(());
                            }
                        }
                    }
                }
            });

            if ensure_system_head {
                let mut conversation = actor.chat_state_handle.get_conversation().await;
                if !matches!(conversation.first(), Some(ConversationItem::System(_))) {
                    conversation.insert(0, ConversationItem::system("c3 resumed system prompt"));
                    assert!(
                        actor
                            .chat_state_handle
                            .replace_conversation_guarded_acked(conversation)
                            .await,
                        "resumed writeback session must install System head"
                    );
                    actor.native_form_latch.lock().shift_for_insert(0);
                }
            }
            kpu4_restore_searchable_tools(&actor).await;
            kpu4_configure_messages_row(&actor, server, "test").await;

            Self {
                landed_info,
                actor: Some(actor),
                persistence: Some(persistence),
                tasks: vec![gateway_task, sampler_task, event_task],
                _models: models,
            }
        }

        pub(crate) async fn open_new(
            server: &MockInferenceServer,
            auth_manager: Arc<xai_grok_login::AuthManager>,
            info: crate::session::info::Info,
        ) -> Self {
            let (persistence, _) = crate::session::persistence::new(
                &info,
                acp::ModelId::new("test"),
                Self::session_deps(auth_manager.clone()),
            )
            .await
            .expect("persistence::new writeback");
            Self::build_from_persistence(
                server,
                auth_manager,
                info,
                persistence,
                Vec::new(),
                Default::default(),
                None,
                false,
                false,
            )
            .await
        }

        pub(crate) async fn open_existing(
            server: &MockInferenceServer,
            auth_manager: Arc<xai_grok_login::AuthManager>,
            info: crate::session::info::Info,
            pull_client: Option<&crate::remote::BackendClient>,
            ensure_system_head: bool,
        ) -> (Self, crate::session::persistence::Summary) {
            let (persisted, persistence) = crate::session::persistence::load_light(
                &info,
                pull_client,
                true,
                Self::session_deps(auth_manager.clone()),
            )
            .await
            .expect("persistence::load_light writeback");
            let latch = crate::session::persistence::NativeFormLatch::resolve_initial(
                persisted.summary.native_form_latch,
                &persisted.chat_history,
            );
            let prefix_len = persisted.summary.inherited_prefix_len;
            let summary = persisted.summary;
            let session = Self::build_from_persistence(
                server,
                auth_manager,
                info,
                persistence,
                persisted.chat_history,
                latch,
                prefix_len,
                true,
                ensure_system_head,
            )
            .await;
            (session, summary)
        }

        pub(crate) async fn pull_and_resume(
            server: &MockInferenceServer,
            auth_manager: Arc<xai_grok_login::AuthManager>,
            info: crate::session::info::Info,
            backend_url: &str,
        ) -> (Self, crate::session::persistence::Summary) {
            let client = crate::remote::BackendClient::with_base_url(backend_url)
                .with_auth_manager(auth_manager.clone());
            let pull_res = crate::remote::pull_session_to_local(&info.id.0, &client)
                .await
                .expect("pull_session_to_local");
            let crate::remote::PullResult::Hydrated(pulled_info) = pull_res else {
                panic!("expected PullResult::Hydrated, got {pull_res:?}");
            };
            Self::open_existing(server, auth_manager, pulled_info, Some(&client), true).await
        }

        pub(crate) fn actor(&self) -> &Arc<SessionActor> {
            self.actor
                .as_ref()
                .expect("WritebackPullTestSession not shut down")
        }

        pub(crate) fn queue_acp_update(&self, text: &str) {
            let notification = acp::SessionNotification::new(
                self.actor().session_info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                    acp::ContentBlock::Text(acp::TextContent::new(text)),
                )),
            );
            self.persistence
                .as_ref()
                .expect("WritebackPullTestSession not shut down")
                .tx
                .send(PersistenceMsg::Update(
                    crate::session::storage::SessionUpdate::Acp(Box::new(notification)),
                ))
                .expect("persistence alive");
        }

        pub(crate) async fn flush_persistence(&self) {
            let _ =
                crate::session::replay_events::flush_replay_actor(&self.actor().event_tx).await;
            let (respond_to, ack) = tokio::sync::oneshot::channel();
            self.persistence
                .as_ref()
                .expect("WritebackPullTestSession not shut down")
                .tx
                .send(PersistenceMsg::FlushAndAck { respond_to })
                .expect("persistence alive");
            ack.await
                .expect("flush ack recv")
                .expect("flush ack ok");
        }

        /// Shuts the session down, then asserts the phase landed in `home`: the session dir sits under the phase's guarded home and holds `summary.json` and `updates.jsonl`. Call it with the phase's `TestGrokHomeGuard` still set.
        pub(crate) async fn shutdown_in(self, home: &std::path::Path) {
            let info = self.landed_info.clone();
            self.shutdown().await;
            let dir = crate::session::persistence::session_dir(&info);
            assert!(
                dir.starts_with(home),
                "session dir {} must sit under the phase's guarded home {}",
                dir.display(),
                home.display()
            );
            for file in ["summary.json", "updates.jsonl"] {
                assert!(
                    dir.join(file).is_file(),
                    "{file} must land in the phase's guarded session dir {}",
                    dir.display()
                );
            }
        }
        pub(crate) async fn shutdown(mut self) {
            let weak_tx = self.persistence.as_ref().map(|p| p.tx.downgrade());
            for task in self.tasks.drain(..) {
                task.abort();
                let _ = task.await;
            }
            self.actor.take();
            self.persistence.take();
            if let Some(weak_tx) = weak_tx {
                for _ in 0..64 {
                    if weak_tx.strong_count() == 0 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
            tokio::task::yield_now().await;
        }
    }
}
