//! Pull-on-miss imports a backend session into the local journal.

use crate::remote::client::{BackendClient, BackendError};

#[derive(Debug)]
pub enum PullResult {
    /// Written to local storage. The [`Info`] cwd comes from the backend (may differ from caller's).
    Hydrated(crate::session::info::Info),
    /// Not found on the backend.
    NotFound,
}

/// Fetched remote session payload awaiting fenced local hydration under `Opening` (F5).
pub(crate) struct FetchedRemoteSession {
    pub(crate) info: crate::session::info::Info,
    loaded: crate::remote::client::LoadDataResponse,
}

/// Fetch and validate one backend session without touching the local filesystem (F5).
pub(crate) async fn fetch_remote_session(
    session_id: &str,
    client: &BackendClient,
) -> Result<Option<FetchedRemoteSession>, BackendError> {
    crate::session::storage::journal_v2::validate_id(session_id).map_err(|source| {
        BackendError::Hydration {
            path: Default::default(),
            source,
        }
    })?;
    if crate::session::tombstone::is_deleted(session_id) {
        return Err(BackendError::SessionDeleted {
            session_id: session_id.to_owned(),
        });
    }
    let loaded = match client.load_session_data(session_id).await {
        Ok(resp) => resp,
        Err(BackendError::SessionNotFound { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };

    let remote = match loaded.session.as_ref() {
        Some(s) => s,
        None => return Ok(None),
    };

    // cwd is required for local dir placement; null means the session predates cwd writeback
    let cwd = match remote.cwd.as_ref() {
        Some(cwd) => cwd,
        None => {
            tracing::warn!(session_id, "Cannot pull session: backend has cwd=null");
            return Ok(None);
        }
    };

    let info = crate::session::info::Info {
        id: agent_client_protocol::SessionId::new(std::sync::Arc::from(session_id)),
        cwd: cwd.clone(),
    };
    let dir = crate::session::persistence::session_dir(&info);
    if remote.session_id != session_id {
        return Err(BackendError::Hydration {
            path: dir,
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "backend returned a different session id",
            ),
        });
    }
    Ok(Some(FetchedRemoteSession { info, loaded }))
}

/// Hydrate an already-fetched remote session into its local directory (must be called
/// under the target directory's `Opening` reservation).
pub(crate) async fn hydrate_fetched_session(
    fetched: FetchedRemoteSession,
) -> Result<crate::session::info::Info, BackendError> {
    let FetchedRemoteSession { info, loaded } = fetched;
    let dir = crate::session::persistence::session_dir(&info);
    #[cfg(test)]
    let home = crate::session::persistence::effective_grok_home();
    #[cfg(not(test))]
    let home = crate::util::grok_home::grok_home();
    let placement = info.clone();
    let error_path = dir.clone();
    let num_messages = tokio::task::spawn_blocking(move || {
        let target =
            crate::session::persistence::ensure_owner_only_session_dir_in(&home, &placement)
                .map_err(|source| BackendError::Hydration { path: dir, source })?;
        hydrate::write_to_dir(&target, &loaded)
    })
    .await
    .map_err(|e| BackendError::Hydration {
        path: error_path,
        source: std::io::Error::other(e),
    })??;

    tracing::info!(
        session_id = %info.id.0,
        cwd = %info.cwd,
        num_messages,
        "Pulled session from backend"
    );

    Ok(info)
}

/// Fetch and publish one backend session.
pub async fn pull_session_to_local(
    session_id: &str,
    client: &BackendClient,
) -> Result<PullResult, BackendError> {
    let Some(fetched) = fetch_remote_session(session_id, client).await? else {
        return Ok(PullResult::NotFound);
    };
    let info = hydrate_fetched_session(fetched).await?;
    Ok(PullResult::Hydrated(info))
}

pub(crate) mod hydrate {
    use std::path::Path;
    use std::sync::Arc;

    use crate::remote::client::{BackendError, LoadDataResponse, LoadedMessage, SessionInfo};
    use crate::session::info::Info;
    use crate::session::persistence::{
        CHAT_FORMAT_VERSION, Summary, default_model_id, sanitize_and_cap_title,
    };
    use crate::session::storage::{SUMMARY_FILE, UPDATES_FILE};

    fn io_err(path: &Path, source: std::io::Error) -> BackendError {
        BackendError::Hydration {
            path: path.to_path_buf(),
            source,
        }
    }

    /// Build the update stream and summary in memory and publish both with the rebuilt history.
    pub(super) fn write_to_dir(
        dir: &Path,
        loaded: &LoadDataResponse,
    ) -> Result<usize, BackendError> {
        let remote = loaded
            .session
            .as_ref()
            .expect("caller checked session.is_some()");

        let info = Info {
            id: agent_client_protocol::SessionId::new(Arc::from(remote.session_id.as_str())),
            cwd: remote.cwd.clone().expect("caller verified cwd is Some"),
        };

        let messages = loaded.messages.as_deref().unwrap_or_default();
        let updates = encode_updates(messages, &info.id)?;
        let num_messages = updates.lines().count();
        let summary = build_summary(&info, remote, num_messages);
        if crate::session::tombstone::is_deleted(&remote.session_id) {
            return Err(BackendError::SessionDeleted {
                session_id: remote.session_id.clone(),
            });
        }
        crate::session::storage::journal_v2::import(
            dir,
            vec![
                (UPDATES_FILE.to_owned(), updates.into_bytes()),
                (SUMMARY_FILE.to_owned(), serde_json::to_vec(&summary)?),
            ],
        )
        .map_err(|e| io_err(dir, e))?;
        Ok(num_messages)
    }

    fn build_summary(info: &Info, remote: &SessionInfo, num_messages: usize) -> Summary {
        let meta = remote.metadata.as_ref();

        let model_id = meta
            .and_then(|m| m.get("modelId").or_else(|| m.get("model_id")))
            .and_then(|v| v.as_str())
            .map(agent_client_protocol::ModelId::new)
            .unwrap_or_else(default_model_id);

        let parent_session_id = meta
            .and_then(|m| {
                m.get("parentSessionId")
                    .or_else(|| m.get("parent_session_id"))
            })
            .and_then(|v| v.as_str())
            .map(String::from);

        // Pull does not go through the rename extension, so strip and cap here before this reaches `display_name` `save_session_data` writes the metadata blob, not the session-row title (`upsert` there passes title=None)
        // Prefer an explicit blob title, including blank (meaning cleared), so a stale row cannot resurrect a pin or clobber a metadata-only rename
        let remote_title = match meta.and_then(|m| m.get("title")) {
            Some(v) => v.as_str().and_then(sanitize_and_cap_title),
            None => remote.title.as_deref().and_then(sanitize_and_cap_title),
        };
        let generated_title = if remote_title_is_manual(meta) {
            remote_title.clone()
        } else {
            None
        };
        let title_is_manual = generated_title.is_some();

        // Only adopt a parseable agent id; anything else is treated as absent so cold spawn mints a fresh one
        let remote_agent_id = meta.and_then(|m| {
            m.get("agentId")
                .or_else(|| m.get("agent_id"))
                .and_then(|v| v.as_str())
                .and_then(xai_message_delivery_core::AgentId::parse)
                .map(|id| id.as_str().to_owned())
        });
        let mut summary = Summary {
            info: info.clone(),
            agent_id: remote_agent_id,
            // A pulled session is a new activation; mint attempt_id on cold spawn.
            attempt_id: None,
            cwd_generation: 0,
            previous_cwd: None,
            pending_cwd_switch_reminder: None,
            cwd_switch_bookkeeping_generation: 0,
            session_summary: remote_title.unwrap_or_default(),
            created_at: parse_rfc3339_or_now(remote.created_at.as_deref()),
            updated_at: parse_rfc3339_or_now(remote.updated_at.as_deref()),
            num_messages,
            num_chat_messages: 0, // Recomputed from the accepted chat projection on import.
            current_model_id: model_id,
            parent_session_id,
            forked_at: None,
            collection_id: None,
            next_trace_turn: 0,
            chat_format_version: CHAT_FORMAT_VERSION,
            prompt_display_cwd: None,
            session_kind: None,
            fork_context_source: None,
            fork_parent_prompt_id: None,
            inherited_prefix_len: None,
            hidden: None,
            source_workspace_dir: None,
            git_root_dir: None,
            git_remotes: Vec::new(),
            head_commit: None,
            head_branch: None,
            request_id: None,
            // Record the *local* grok_home (where this hydrated copy lives), not the original remote session's, since reconstruction runs locally
            grok_home: crate::session::persistence::grok_home_string(),
            last_active_at: None,
            generated_title,
            title_is_manual,
            worktree_label: None,
            agent: Default::default(),
            search_route: None,
            // Hydrated locally: record the profile this process runs under
            sandbox_profile: xai_grok_sandbox::configured_profile_name().map(String::from),
            reasoning_effort: None,
            context_window: None,
            last_turn_summary: None,
            last_turn_summary_prompt_id: None,
            last_recap: None,
        };
        if let Some(identity) = crate::session::worktree::worktree_identity_for_cwd(&info.cwd) {
            summary.stamp_worktree_identity(&identity);
        }

        summary
    }

    /// Filter malformed and non-session notifications before replay. Remote copies
    /// can contain the originating session ID, so bind each accepted row to this session.
    pub(super) fn encode_updates(
        messages: &[LoadedMessage],
        id: &agent_client_protocol::SessionId,
    ) -> Result<String, serde_json::Error> {
        use crate::session::storage::{SessionUpdate, SessionUpdateEnvelope};

        let mut updates = String::new();
        for msg in messages {
            let Ok(envelope) = serde_json::from_str::<SessionUpdateEnvelope>(&msg.content) else {
                continue;
            };
            if !matches!(
                envelope.method.as_str(),
                "session/update" | "_x.ai/session/update"
            ) {
                continue;
            }
            let Ok(mut update) = envelope.into_update() else {
                continue;
            };
            match &mut update {
                SessionUpdate::Acp(notification) => notification.session_id = id.clone(),
                SessionUpdate::Xai(notification) => notification.session_id = id.clone(),
            }
            let mut row = SessionUpdateEnvelope::from_update(&update)?;
            row.timestamp = 0;
            updates.push_str(&serde_json::to_string(&row)?);
            updates.push('\n');
        }
        Ok(updates)
    }

    fn parse_rfc3339_or_now(s: Option<&str>) -> chrono::DateTime<chrono::Utc> {
        s.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(chrono::Utc::now)
    }

    fn remote_title_is_manual(meta: Option<&serde_json::Value>) -> bool {
        meta.and_then(|m| {
            m.get("title_is_manual")
                .or_else(|| m.get("titleIsManual"))
                .and_then(|v| v.as_bool())
        })
        .unwrap_or(false)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::remote::client::LoadedMessage;

    #[test]
    #[serial_test::serial]
    fn hydrated_summary_stamps_worktree_identity_for_worktree_cwd() {
        let home = tempfile::TempDir::new().unwrap();
        let _env = xai_grok_test_support::EnvGuard::set("GROK_HOME", home.path());
        let cwd = home.path().join("worktrees").join("xai").join("fix-bug");
        std::fs::create_dir_all(&cwd).unwrap();

        let data = crate::remote::client::LoadDataResponse {
            messages: None,
            session: Some(crate::remote::client::SessionInfo {
                session_id: "pulled-worktree".into(),
                title: None,
                cwd: Some(cwd.to_string_lossy().into_owned()),
                status: None,
                created_at: None,
                updated_at: None,
                metadata: None,
            }),
        };
        let dir = home.path().join("pulled-worktree");
        super::hydrate::write_to_dir(&dir, &data).unwrap();

        let summary = crate::session::SessionTranscriptReader::open(&dir)
            .unwrap()
            .summary()
            .unwrap();
        assert_eq!(summary.session_kind.as_deref(), Some("worktree"));
        assert_eq!(summary.worktree_label.as_deref(), Some("fix-bug"));
        assert!(summary.source_workspace_dir.is_none());
    }

    fn remote_chunk(text: &str) -> LoadedMessage {
        use agent_client_protocol as acp;
        let update = acp::SessionNotification::new(
            acp::SessionId::new("origin"),
            acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new(text.to_owned()),
            ))),
        );
        LoadedMessage {
            id: "1".into(),
            content: crate::session::export::ExportedMessage::from_notification(&update).content,
            timestamp: None,
        }
    }

    #[test]
    fn hydrate_writes_valid_updates_jsonl() {
        let messages = [remote_chunk("hello"), remote_chunk("world")];
        let id = agent_client_protocol::SessionId::new("destination");
        let content = super::hydrate::encode_updates(&messages, &id).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);

        for line in &lines {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(
                v.pointer("/timestamp").unwrap_or(&serde_json::Value::Null),
                0
            );
            assert_eq!(
                v.pointer("/method").unwrap_or(&serde_json::Value::Null),
                "session/update"
            );
            assert_eq!(v.pointer("/params/sessionId").unwrap(), "destination");
        }
    }

    #[test]
    fn rebuild_chat_history_merges_chunks() {
        use crate::session::export::ExportedMessage;
        use agent_client_protocol::{ContentBlock, ContentChunk, SessionUpdate, TextContent};
        use std::sync::Arc;

        // Build ACP notifications matching the RemoteSync path
        let sid = agent_client_protocol::SessionId::new(Arc::from("test"));
        let notifications = [
            agent_client_protocol::SessionNotification::new(
                sid.clone(),
                SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new("hello "),
                ))),
            ),
            agent_client_protocol::SessionNotification::new(
                sid.clone(),
                SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new("world"),
                ))),
            ),
            agent_client_protocol::SessionNotification::new(
                sid.clone(),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new("hi back"),
                ))),
            ),
        ];

        // Serialize through ExportedMessage (writeback path)
        let messages: Vec<LoadedMessage> = notifications
            .iter()
            .map(|n| {
                let exported = ExportedMessage::from_notification(n);
                LoadedMessage {
                    id: "x".into(),
                    content: exported.content,
                    timestamp: None,
                }
            })
            .collect();

        let data = crate::remote::client::LoadDataResponse {
            messages: Some(messages),
            session: Some(crate::remote::client::SessionInfo {
                session_id: "test".into(),
                title: None,
                cwd: Some("/tmp".into()),
                status: None,
                created_at: None,
                updated_at: None,
                metadata: None,
            }),
        };
        let tmp = tempfile::TempDir::new().unwrap();
        // Subdir so the owner-only assertion covers a dir write_to_dir created.
        let dir = tmp.path().join("test");
        super::hydrate::write_to_dir(&dir, &data).unwrap();

        #[cfg(unix)]
        assert_eq!(
            crate::test_support::unix_mode(&dir),
            0o700,
            "hydrated session dir must be owner-only"
        );

        assert!(!dir.join("updates.jsonl").exists());
        assert!(!dir.join("chat_history.jsonl").exists());
        let view = crate::session::SessionTranscriptReader::open(&dir).unwrap();
        assert!(view.active_segment().is_some());
        let items = view.chat_history().unwrap();

        let [user, agent] = items.as_slice() else {
            panic!("should have 1 user + 1 agent item: {items:?}");
        };
        assert!(matches!(user, crate::sampling::ConversationItem::User(_)));
        assert!(matches!(
            agent,
            crate::sampling::ConversationItem::Assistant(_)
        ));
        if let crate::sampling::ConversationItem::User(u) = user {
            let text: String = u
                .content
                .iter()
                .filter_map(|p| match p {
                    crate::sampling::ContentPart::Text { text } => Some(text.as_ref()),
                    _ => None,
                })
                .collect();
            assert_eq!(text, "hello world");
        }
    }

    #[test]
    fn rebuild_chat_history_preserves_user_images() {
        use crate::session::export::ExportedMessage;
        use agent_client_protocol::{
            ContentBlock, ContentChunk, ImageContent, SessionUpdate, TextContent,
        };
        use std::sync::Arc;

        let sid = agent_client_protocol::SessionId::new(Arc::from("test"));
        let notifications = [
            agent_client_protocol::SessionNotification::new(
                sid.clone(),
                SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new("look at this"),
                ))),
            ),
            agent_client_protocol::SessionNotification::new(
                sid.clone(),
                SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Image(
                    ImageContent::new(String::new(), String::new())
                        .uri(Some("data:image/png;base64,abc".into())),
                ))),
            ),
            agent_client_protocol::SessionNotification::new(
                sid.clone(),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new("I see an image"),
                ))),
            ),
        ];

        let messages: Vec<LoadedMessage> = notifications
            .iter()
            .map(|n| LoadedMessage {
                id: "x".into(),
                content: ExportedMessage::from_notification(n).content,
                timestamp: None,
            })
            .collect();

        let data = crate::remote::client::LoadDataResponse {
            messages: Some(messages),
            session: Some(crate::remote::client::SessionInfo {
                session_id: "test".into(),
                title: None,
                cwd: Some("/tmp".into()),
                status: None,
                created_at: None,
                updated_at: None,
                metadata: None,
            }),
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("test");
        super::hydrate::write_to_dir(&dir, &data).unwrap();
        let items = crate::session::SessionTranscriptReader::open(&dir)
            .unwrap()
            .chat_history()
            .unwrap();

        let [user, _agent] = items.as_slice() else {
            panic!("should have 1 user + 1 agent item, got {}", items.len());
        };
        if let crate::sampling::ConversationItem::User(u) = user {
            let [text, image] = u.content.as_slice() else {
                panic!("should have text + image parts: {:?}", u.content);
            };
            assert!(matches!(text, crate::sampling::ContentPart::Text { .. }));
            assert!(matches!(image, crate::sampling::ContentPart::Image { .. }));
        } else {
            panic!("expected User item");
        }
    }

    #[tokio::test]
    async fn remote_import_and_share_exclude_discarded_updates() {
        use crate::extensions::notification::{SessionNotification, SessionUpdate};
        use crate::session::export::{ExportedMessage, ExportedSession};
        let xai_row = |update| {
            let n = SessionNotification {
                session_id: agent_client_protocol::SessionId::new("origin"),
                update,
                meta: None,
            };
            LoadedMessage {
                id: "xai".into(),
                content: ExportedMessage::from_xai_notification(&n).content,
                timestamp: None,
            }
        };
        let data = crate::remote::client::LoadDataResponse {
            messages: Some(vec![
                remote_chunk("discarded"),
                xai_row(SessionUpdate::RewindMarker {
                    target_prompt_index: 0,
                    created_at: "2026-01-01T00:00:00Z".into(),
                }),
                remote_chunk("accepted"),
                xai_row(SessionUpdate::DiffReview {
                    content: Vec::new(),
                }),
            ]),
            session: Some(crate::remote::client::SessionInfo {
                session_id: "pulled".into(),
                title: None,
                cwd: Some("/workspace".into()),
                status: None,
                created_at: None,
                updated_at: None,
                metadata: None,
            }),
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = crate::session::persistence::TestGrokHomeGuard::set(tmp.path());
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("pulled"),
            cwd: "/workspace".into(),
        };
        let dir = crate::session::persistence::session_dir(&info);
        super::hydrate::write_to_dir(&dir, &data).unwrap();
        let view = crate::session::SessionTranscriptReader::open(&dir).unwrap();
        assert_eq!(view.summary().unwrap().num_messages, 2);
        assert_eq!(view.updates().unwrap().len(), 2);
        let chat = serde_json::to_string(&view.chat_history().unwrap()).unwrap();
        assert!(chat.contains("accepted"));
        assert!(!chat.contains("discarded"));
        let (exported, _) = ExportedSession::from_local_session(&info, None)
            .await
            .unwrap();
        let methods: Vec<_> = exported
            .messages
            .iter()
            .map(|message| {
                assert!(!message.content.contains("discarded"));
                let row: serde_json::Value = serde_json::from_str(&message.content).unwrap();
                assert_eq!(row["params"]["sessionId"], "pulled");
                row["method"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(methods, ["session/update", "_x.ai/session/update"]);
    }

    #[test]
    fn hydrate_skips_invalid_messages() {
        let messages = [
            remote_chunk("first"),
            LoadedMessage {
                id: "bad".into(),
                content: "not valid json".into(),
                timestamp: None,
            },
            LoadedMessage {
                id: "invalid-update".into(),
                content: r#"{"method":"session/update","params":{"x":1}}"#.into(),
                timestamp: None,
            },
            remote_chunk("last"),
        ];
        let id = agent_client_protocol::SessionId::new("destination");
        let content = super::hydrate::encode_updates(&messages, &id).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "invalid message should be skipped");
    }

    fn hydrate_summary(
        title: Option<&str>,
        metadata: Option<serde_json::Value>,
    ) -> crate::session::persistence::Summary {
        let data = crate::remote::client::LoadDataResponse {
            messages: None,
            session: Some(crate::remote::client::SessionInfo {
                session_id: "pull-title".into(),
                title: title.map(str::to_owned),
                cwd: Some("/tmp".into()),
                status: None,
                created_at: None,
                updated_at: None,
                metadata,
            }),
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("pull-title");
        super::hydrate::write_to_dir(&dir, &data).unwrap();
        crate::session::SessionTranscriptReader::open(&dir)
            .unwrap()
            .summary()
            .unwrap()
    }

    #[test]
    fn hydrate_adopts_only_parseable_remote_agent_id() {
        let valid = hydrate_summary(None, Some(serde_json::json!({ "agentId": "ag1.c0ffee" })));
        assert_eq!(valid.agent_id.as_deref(), Some("ag1.c0ffee"));
        assert!(valid.attempt_id.is_none());

        let snake = hydrate_summary(None, Some(serde_json::json!({ "agent_id": "ag1.c0ffee" })));
        assert_eq!(snake.agent_id.as_deref(), Some("ag1.c0ffee"));

        let invalid = hydrate_summary(
            None,
            Some(serde_json::json!({ "agentId": "legacy-session-id" })),
        );
        assert!(invalid.agent_id.is_none());

        let empty = hydrate_summary(None, Some(serde_json::json!({ "agentId": "" })));
        assert!(empty.agent_id.is_none());
    }

    #[test]
    fn hydrate_restores_title_is_manual_and_generated_title() {
        let summary = hydrate_summary(
            Some("Pinned hop"),
            Some(serde_json::json!({ "title_is_manual": true })),
        );
        assert!(summary.title_is_manual);
        assert_eq!(summary.generated_title.as_deref(), Some("Pinned hop"));
        assert_eq!(summary.manual_title_opt().as_deref(), Some("Pinned hop"));
    }

    #[test]
    fn hydrate_accepts_camel_case_title_is_manual() {
        let summary = hydrate_summary(
            Some("Camel"),
            Some(serde_json::json!({ "titleIsManual": true })),
        );
        assert!(summary.title_is_manual);
        assert_eq!(summary.generated_title.as_deref(), Some("Camel"));
    }

    #[test]
    fn hydrate_defaults_title_is_manual_false_when_absent() {
        let summary = hydrate_summary(Some("Auto remote"), None);
        assert!(!summary.title_is_manual);
        assert!(summary.generated_title.is_none());
        assert!(summary.manual_title_opt().is_none());
        assert_eq!(summary.display_title(), "Auto remote");
    }

    #[test]
    fn hydrate_ignores_manual_flag_over_blank_title() {
        let summary = hydrate_summary(
            Some("   "),
            Some(serde_json::json!({ "title_is_manual": true })),
        );
        assert!(!summary.title_is_manual);
        assert!(summary.generated_title.is_none());
        assert!(summary.manual_title_opt().is_none());
    }

    #[test]
    fn hydrate_ignores_manual_flag_over_none_title() {
        let summary = hydrate_summary(None, Some(serde_json::json!({ "title_is_manual": true })));
        assert!(!summary.title_is_manual);
        assert!(summary.generated_title.is_none());
        assert!(summary.manual_title_opt().is_none());
    }

    #[test]
    fn hydrate_prefers_metadata_title_over_stale_session_row() {
        let summary = hydrate_summary(
            Some("stale auto row"),
            Some(serde_json::json!({
                "title": "Pinned hop",
                "title_is_manual": true
            })),
        );
        assert!(summary.title_is_manual);
        assert_eq!(summary.generated_title.as_deref(), Some("Pinned hop"));
        assert_eq!(summary.manual_title_opt().as_deref(), Some("Pinned hop"));
        assert_eq!(summary.display_title(), "Pinned hop");
    }

    #[test]
    fn hydrate_blank_metadata_title_does_not_fall_back_to_stale_row() {
        let summary = hydrate_summary(
            Some("stale pinned row"),
            Some(serde_json::json!({
                "title": "",
                "title_is_manual": false
            })),
        );
        assert!(!summary.title_is_manual);
        assert!(summary.generated_title.is_none());
        assert!(summary.manual_title_opt().is_none());
        assert_eq!(summary.session_summary, "");
    }

    #[test]
    fn hydrate_from_summary_export_round_trips_manual_flag() {
        use crate::session::export::ExportedMetadata;
        use crate::session::info::Info;

        let info = Info {
            id: agent_client_protocol::SessionId::new("export-pull"),
            cwd: "/tmp".into(),
        };
        let mut summary = crate::session::persistence::Summary::new(
            &info,
            agent_client_protocol::ModelId::new("test-model"),
        )
        .unwrap();
        summary.generated_title = Some("Pinned hop".into());
        summary.title_is_manual = true;
        summary.session_summary = "stale auto".into();
        summary.parent_session_id = Some("parent-session".into());
        let meta = ExportedMetadata::from_summary(&summary);
        let json = serde_json::to_value(&meta).unwrap();
        let pulled = hydrate_summary(meta.title.as_deref(), Some(json));
        assert_eq!(pulled.manual_title_opt().as_deref(), Some("Pinned hop"));
        assert_eq!(pulled.display_title(), "Pinned hop");
        assert_eq!(pulled.parent_session_id, summary.parent_session_id);
        assert_eq!(pulled.current_model_id, summary.current_model_id);
    }

    #[test]
    fn hydrate_stale_exported_flag_does_not_promote_auto_fallback() {
        use crate::session::export::ExportedMetadata;
        use crate::session::info::Info;

        let info = Info {
            id: agent_client_protocol::SessionId::new("stale-hop"),
            cwd: "/tmp".into(),
        };
        let mut summary = crate::session::persistence::Summary::new(
            &info,
            agent_client_protocol::ModelId::new("test-model"),
        )
        .unwrap();
        summary.session_summary = "auto first-prompt summary".into();
        summary.generated_title = Some("   ".into());
        summary.title_is_manual = true;
        let meta = ExportedMetadata::from_summary(&summary);
        let pulled = hydrate_summary(
            meta.title.as_deref(),
            Some(serde_json::to_value(&meta).unwrap()),
        );
        assert!(pulled.manual_title_opt().is_none());
        assert!(!pulled.title_is_manual);
    }

    #[test]
    fn hydrate_strips_controls_and_caps_pulled_title() {
        use crate::session::persistence::MAX_TITLE_SCALARS;

        let dirty = format!("\u{1b}]0;PWNED\u{07}{}", "é".repeat(MAX_TITLE_SCALARS + 10));
        let summary = hydrate_summary(
            Some(&dirty),
            Some(serde_json::json!({ "title_is_manual": true })),
        );
        const PREFIX: &str = "]0;PWNED";
        let expected = format!(
            "{PREFIX}{}",
            "é".repeat(MAX_TITLE_SCALARS - PREFIX.chars().count())
        );
        assert_eq!(summary.display_title(), expected);
        assert_eq!(summary.display_title().chars().count(), MAX_TITLE_SCALARS);
        assert!(summary.title_is_manual);
        assert_eq!(
            summary.manual_title_opt().as_deref(),
            Some(expected.as_str())
        );
    }

    #[derive(Clone, Debug)]
    struct RecordedSaveCall {
        session_id: String,
    }

    #[derive(Clone, Debug)]
    struct RecordedUpsertCall {
        session_id: String,
    }

    #[derive(Clone, Debug, Default)]
    struct StoredMockSession {
        info: Option<crate::remote::client::SessionInfo>,
        messages: Vec<crate::remote::client::LoadedMessage>,
    }

    #[derive(Default)]
    struct MockBackendInner {
        sessions: std::collections::HashMap<String, StoredMockSession>,
        /// Every session write and delete in arrival order, per id (R-pr80-fence ordering checks).
        write_log: Vec<(String, &'static str)>,
        /// GET /sessions/{id}/data calls, per id.
        read_calls: Vec<String>,
        /// Ids whose next PUT answers 401 once (D2: the auth retry resend).
        unauthorized_once: std::collections::HashSet<String>,
        save_calls: Vec<RecordedSaveCall>,
        upsert_calls: Vec<RecordedUpsertCall>,
        /// Raw request bodies in arrival order, so a test can tell an absent `metadata` key from `metadata:null`.
        raw_save_bodies: Vec<(String, serde_json::Value)>,
        raw_upsert_bodies: Vec<(String, serde_json::Value)>,
        holds: std::collections::HashMap<(MockRoute, String), MockHold>,
        get_faults: std::collections::HashSet<String>,
        /// Delete requests in arrival order, so a test can tell which routes a delete used and in what order.
        delete_calls: Vec<(MockDeleteRoute, String)>,
        /// A status to answer a delete route with instead of the real behavior; the call is still recorded.
        delete_faults: std::collections::HashMap<(MockDeleteRoute, String), u16>,
    }

    /// A backend delete route the session-delete tests record and can fail.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum MockDeleteRoute {
        /// DELETE /sessions/{id}/data: clears the messages and keeps the session row readable, as the live backend does.
        Data,
        /// DELETE /sessions/{id}: removes the session row.
        Row,
    }

    /// A backend write route the sync tests can hold.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum MockRoute {
        /// PUT /sessions/{id}
        Upsert,
        /// POST /sessions/{id}/data
        Save,
    }

    /// Parks the first request on one route for one session until released; later requests on that route pass
    /// straight through (and are counted). The parked request is recorded and applied only after release, so it
    /// lands after anything that arrived while it was parked.
    struct MockHold {
        gate: std::sync::Arc<tokio::sync::Semaphore>,
        arrived: usize,
    }

    async fn pass_mock_hold(state: &MockBackendState, route: MockRoute, id: &str) {
        let gate = {
            let mut inner = state.inner.lock().unwrap();
            inner
                .holds
                .get_mut(&(route, id.to_owned()))
                .and_then(|hold| {
                    hold.arrived += 1;
                    (hold.arrived == 1).then(|| hold.gate.clone())
                })
        };
        if let Some(gate) = gate {
            state.notify.notify_waiters();
            // release() closes the semaphore, which fails the acquire and lets the request through.
            let _ = gate.acquire().await;
        }
    }

    #[derive(Clone, Default)]
    struct MockBackendState {
        inner: std::sync::Arc<std::sync::Mutex<MockBackendInner>>,
        notify: std::sync::Arc<tokio::sync::Notify>,
    }

    pub(crate) struct MockBackendServer {
        url: String,
        state: MockBackendState,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockBackendServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    /// N-m1-5: the raw-body handlers keep the Content-Type check that `axum::Json` applied.
    fn mock_body_is_json(headers: &axum::http::HeaderMap) -> bool {
        headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                let mime = v.split(';').next().unwrap_or("").trim();
                mime == "application/json" || mime.ends_with("+json")
            })
    }

    async fn mock_upsert_session(
        axum::extract::Path(id): axum::extract::Path<String>,
        axum::extract::State(state): axum::extract::State<MockBackendState>,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> axum::http::StatusCode {
        if !mock_body_is_json(&headers) {
            return axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE;
        }
        let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return axum::http::StatusCode::BAD_REQUEST;
        };
        {
            let mut inner = state.inner.lock().unwrap();
            if inner.unauthorized_once.remove(&id) {
                return axum::http::StatusCode::UNAUTHORIZED;
            }
        }
        let Ok(req) =
            serde_json::from_value::<crate::remote::client::UpsertSessionRequest>(raw.clone())
        else {
            return axum::http::StatusCode::UNPROCESSABLE_ENTITY;
        };
        pass_mock_hold(&state, MockRoute::Upsert, &id).await;
        {
            let mut inner = state.inner.lock().unwrap();
            inner.raw_upsert_bodies.push((id.clone(), raw));
            inner.write_log.push((id.clone(), "PUT"));
            inner.upsert_calls.push(RecordedUpsertCall {
                session_id: id.clone(),
            });
            let entry = inner.sessions.entry(id.clone()).or_default();
            let mut info = entry
                .info
                .take()
                .unwrap_or(crate::remote::client::SessionInfo {
                    session_id: id.clone(),
                    title: None,
                    cwd: None,
                    status: None,
                    created_at: None,
                    updated_at: None,
                    metadata: None,
                });
            info.session_id = id;
            if let Some(title) = req.session.title {
                info.title = Some(title);
            }
            if let Some(cwd) = req.session.cwd {
                info.cwd = Some(cwd);
            }
            if let Some(status) = req.session.status {
                info.status = Some(status);
            }
            if let Some(metadata) = req.session.metadata {
                if info.created_at.is_none() {
                    info.created_at = metadata
                        .get("createdAt")
                        .or_else(|| metadata.get("created_at"))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                }
                if info.updated_at.is_none() {
                    info.updated_at = metadata
                        .get("updatedAt")
                        .or_else(|| metadata.get("updated_at"))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                }
                info.metadata = Some(metadata);
            }
            entry.info = Some(info);
        }
        state.notify.notify_waiters();
        axum::http::StatusCode::OK
    }

    async fn mock_save_session_data(
        axum::extract::Path(id): axum::extract::Path<String>,
        axum::extract::State(state): axum::extract::State<MockBackendState>,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> axum::http::StatusCode {
        if !mock_body_is_json(&headers) {
            return axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE;
        }
        let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return axum::http::StatusCode::BAD_REQUEST;
        };
        let Ok(req) = serde_json::from_value::<crate::remote::client::SaveDataRequest>(raw.clone())
        else {
            return axum::http::StatusCode::UNPROCESSABLE_ENTITY;
        };
        pass_mock_hold(&state, MockRoute::Save, &id).await;
        {
            let mut inner = state.inner.lock().unwrap();
            inner.raw_save_bodies.push((id.clone(), raw));
            inner.write_log.push((id.clone(), "POST_DATA"));
            inner.save_calls.push(RecordedSaveCall {
                session_id: id.clone(),
            });
            let entry = inner.sessions.entry(id.clone()).or_default();
            for msg in req.messages {
                let idx = entry.messages.len();
                entry
                    .messages
                    .push(crate::remote::client::LoadedMessage {
                        id: format!("msg-{idx}"),
                        content: msg.content,
                        timestamp: msg.timestamp,
                    });
            }
            if let Some(meta) = req.metadata {
                let mut info = entry
                    .info
                    .take()
                    .unwrap_or(crate::remote::client::SessionInfo {
                        session_id: id.clone(),
                        title: None,
                        cwd: None,
                        status: Some("active".into()),
                        created_at: None,
                        updated_at: None,
                        metadata: None,
                    });
                info.session_id = id;
                if info.cwd.is_none() {
                    info.cwd = meta.get("cwd").and_then(|v| v.as_str()).map(str::to_owned);
                }
                if info.title.is_none() {
                    info.title = meta
                        .get("title")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                }
                if info.created_at.is_none() {
                    info.created_at = meta
                        .get("createdAt")
                        .or_else(|| meta.get("created_at"))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                }
                info.updated_at = meta
                    .get("updatedAt")
                    .or_else(|| meta.get("updated_at"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                    .or(info.updated_at);
                info.metadata = Some(meta);
                entry.info = Some(info);
            }
        }
        state.notify.notify_waiters();
        axum::http::StatusCode::OK
    }

    fn mock_delete(state: &MockBackendState, route: MockDeleteRoute, id: &str) -> axum::http::StatusCode {
        let status = {
            let mut inner = state.inner.lock().unwrap();
            inner.delete_calls.push((route, id.to_owned()));
            inner.write_log.push((
                id.to_owned(),
                match route {
                    MockDeleteRoute::Data => "DELETE_DATA",
                    MockDeleteRoute::Row => "DELETE_ROW",
                },
            ));
            if let Some(code) = inner.delete_faults.get(&(route, id.to_owned())) {
                axum::http::StatusCode::from_u16(*code).expect("valid injected status")
            } else {
                match route {
                    MockDeleteRoute::Data => match inner.sessions.get_mut(id) {
                        Some(stored) => {
                            stored.messages.clear();
                            axum::http::StatusCode::OK
                        }
                        None => axum::http::StatusCode::NOT_FOUND,
                    },
                    MockDeleteRoute::Row => {
                        if inner.sessions.remove(id).is_some() {
                            axum::http::StatusCode::OK
                        } else {
                            axum::http::StatusCode::NOT_FOUND
                        }
                    }
                }
            }
        };
        state.notify.notify_waiters();
        status
    }

    async fn mock_delete_session_data(
        axum::extract::Path(id): axum::extract::Path<String>,
        axum::extract::State(state): axum::extract::State<MockBackendState>,
    ) -> axum::http::StatusCode {
        mock_delete(&state, MockDeleteRoute::Data, &id)
    }

    async fn mock_delete_session_row(
        axum::extract::Path(id): axum::extract::Path<String>,
        axum::extract::State(state): axum::extract::State<MockBackendState>,
    ) -> axum::http::StatusCode {
        mock_delete(&state, MockDeleteRoute::Row, &id)
    }

    async fn mock_load_session_data(
        axum::extract::Path(id): axum::extract::Path<String>,
        axum::extract::State(state): axum::extract::State<MockBackendState>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let mut inner = state.inner.lock().unwrap();
        inner.read_calls.push(id.clone());
        if inner.get_faults.contains(&id) {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({ "error": "injected load failure" })),
            )
                .into_response();
        }
        let Some(stored) = inner.sessions.get(&id) else {
            return (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({ "error": "session not found" })),
            )
                .into_response();
        };
        let Some(info) = stored.info.clone() else {
            return (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({ "error": "session info not found" })),
            )
                .into_response();
        };
        (
            axum::http::StatusCode::OK,
            axum::Json(crate::remote::client::LoadDataResponse {
                messages: Some(stored.messages.clone()),
                session: Some(info),
            }),
        )
            .into_response()
    }

    impl MockBackendServer {
        pub(crate) async fn start() -> Self {
            let state = MockBackendState::default();
            let app = axum::Router::new()
                .route(
                    "/sessions/{id}",
                    axum::routing::put(mock_upsert_session).delete(mock_delete_session_row),
                )
                .route(
                    "/sessions/{id}/data",
                    axum::routing::post(mock_save_session_data)
                        .get(mock_load_session_data)
                        .delete(mock_delete_session_data),
                )
                .route(
                    "/sessions/{id}/share",
                    axum::routing::post(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                        axum::Json(serde_json::json!({ "permissionId": format!("perm-{id}") }))
                    }),
                )
                .with_state(state.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback mock backend");
            let port = listener.local_addr().unwrap().port();
            let handle = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self {
                url: format!("http://127.0.0.1:{port}"),
                state,
                handle,
            }
        }

        pub(crate) fn url(&self) -> &str {
            &self.url
        }

        pub(crate) fn hold(&self, route: MockRoute, session_id: &str) {
            self.state.inner.lock().unwrap().holds.insert(
                (route, session_id.to_owned()),
                MockHold {
                    gate: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
                    arrived: 0,
                },
            );
        }

        pub(crate) fn release(&self, route: MockRoute, session_id: &str) {
            let hold = self
                .state
                .inner
                .lock()
                .unwrap()
                .holds
                .remove(&(route, session_id.to_owned()));
            if let Some(hold) = hold {
                hold.gate.close();
            }
        }

        /// Makes every GET /sessions/{id}/data for `session_id` fail with 500.
        pub(crate) fn fail_get(&self, session_id: &str) {
            self.state
                .inner
                .lock()
                .unwrap()
                .get_faults
                .insert(session_id.to_owned());
        }

        /// Stores remote metadata for `session_id` as if an earlier writer had put it there.
        pub(crate) fn seed(&self, session_id: &str, metadata: serde_json::Value) {
            let mut inner = self.state.inner.lock().unwrap();
            let entry = inner.sessions.entry(session_id.to_owned()).or_default();
            entry.info = Some(crate::remote::client::SessionInfo {
                session_id: session_id.to_owned(),
                title: None,
                cwd: metadata.get("cwd").and_then(|v| v.as_str()).map(str::to_owned),
                status: Some("active".into()),
                created_at: None,
                updated_at: None,
                metadata: Some(metadata),
            });
        }

        /// Answers one delete route for one session with `status` instead of its real behavior (`None` clears it).
        pub(crate) fn fail_delete(&self, route: MockDeleteRoute, session_id: &str, status: Option<u16>) {
            let mut inner = self.state.inner.lock().unwrap();
            match status {
                Some(code) => {
                    inner.delete_faults.insert((route, session_id.to_owned()), code);
                }
                None => {
                    inner.delete_faults.remove(&(route, session_id.to_owned()));
                }
            }
        }

        /// The delete routes hit for `session_id`, in arrival order.
        pub(crate) fn delete_calls(&self, session_id: &str) -> Vec<MockDeleteRoute> {
            self.state
                .inner
                .lock()
                .unwrap()
                .delete_calls
                .iter()
                .filter(|(_, id)| id == session_id)
                .map(|(route, _)| *route)
                .collect()
        }

        /// The next PUT for one id answers 401.
        pub(crate) fn unauthorized_once(&self, session_id: &str) {
            self.state.inner.lock().unwrap().unauthorized_once.insert(session_id.to_owned());
        }

        /// How many GET /data calls reached the mock for one id.
        pub(crate) fn read_calls(&self, session_id: &str) -> usize {
            self.state.inner.lock().unwrap().read_calls.iter().filter(|id| *id == session_id).count()
        }

        /// The ordered write log for one id.
        pub(crate) fn write_log(&self, session_id: &str) -> Vec<&'static str> {
            let inner = self.state.inner.lock().unwrap();
            inner.write_log.iter().filter(|(id, _)| id == session_id).map(|(_, op)| *op).collect()
        }

        /// Writes for one id that arrived after its last row delete (empty when the row was never deleted).
        pub(crate) fn writes_after_row_delete(&self, session_id: &str) -> Vec<&'static str> {
            let log = self.write_log(session_id);
            match log.iter().rposition(|op| *op == "DELETE_ROW") {
                Some(i) => log[i + 1..].to_vec(),
                None => Vec::new(),
            }
        }

        /// Whether `GET /sessions/{id}/data` would still find the session row.
        pub(crate) fn row_readable(&self, session_id: &str) -> bool {
            self.state
                .inner
                .lock()
                .unwrap()
                .sessions
                .get(session_id)
                .is_some_and(|stored| stored.info.is_some())
        }

        pub(crate) fn upsert_count(&self, session_id: &str) -> usize {
            self.state
                .inner
                .lock()
                .unwrap()
                .upsert_calls
                .iter()
                .filter(|c| c.session_id == session_id)
                .count()
        }

        /// Raw JSON bodies of every `POST /sessions/{id}/data` for the session, in arrival order.
        pub(crate) fn raw_save_bodies(&self, session_id: &str) -> Vec<serde_json::Value> {
            let inner = self.state.inner.lock().unwrap();
            inner
                .raw_save_bodies
                .iter()
                .filter(|(id, _)| id == session_id)
                .map(|(_, body)| body.clone())
                .collect()
        }

        /// Raw JSON bodies of every `PUT /sessions/{id}` for the session, in arrival order.
        pub(crate) fn raw_upsert_bodies(&self, session_id: &str) -> Vec<serde_json::Value> {
            let inner = self.state.inner.lock().unwrap();
            inner
                .raw_upsert_bodies
                .iter()
                .filter(|(id, _)| id == session_id)
                .map(|(_, body)| body.clone())
                .collect()
        }

        pub(crate) fn save_count(&self, session_id: &str) -> usize {
            self.state
                .inner
                .lock()
                .unwrap()
                .save_calls
                .iter()
                .filter(|c| c.session_id == session_id)
                .count()
        }

        pub(crate) fn hold_arrivals(&self, route: MockRoute, session_id: &str) -> usize {
            self.state
                .inner
                .lock()
                .unwrap()
                .holds
                .get(&(route, session_id.to_owned()))
                .map_or(0, |hold| hold.arrived)
        }

        /// Waits until `ready` holds or `within` passes; returns whether it held.
        pub(crate) async fn wait_until(
            &self,
            within: std::time::Duration,
            ready: impl Fn(&Self) -> bool,
        ) -> bool {
            let deadline = tokio::time::Instant::now() + within;
            loop {
                let notified = self.state.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if ready(self) {
                    return true;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return ready(self);
                }
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(remaining.min(std::time::Duration::from_millis(50))) => {}
                }
            }
        }
    }
}
