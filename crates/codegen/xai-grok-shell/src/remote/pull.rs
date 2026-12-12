//! Pull-on-miss: fetch a session from the backend and hydrate local JSONL storage.

use crate::remote::client::{BackendClient, BackendError};

#[derive(Debug)]
pub enum PullResult {
    /// Written to local storage. The [`Info`] cwd comes from the backend (may differ from caller's).
    Hydrated(crate::session::info::Info),
    /// Not found on the backend.
    NotFound,
}

/// Fetch a session from the backend and hydrate local JSONL storage.
pub async fn pull_session_to_local(
    session_id: &str,
    client: &BackendClient,
) -> Result<PullResult, BackendError> {
    let loaded = match client.load_session_data(session_id).await {
        Ok(resp) => resp,
        Err(BackendError::SessionNotFound { .. }) => return Ok(PullResult::NotFound),
        Err(e) => return Err(e),
    };

    let remote = match loaded.session.as_ref() {
        Some(s) => s,
        None => return Ok(PullResult::NotFound),
    };

    // cwd is required for local dir placement; null means the session predates cwd writeback
    let cwd = match remote.cwd.as_ref() {
        Some(cwd) => cwd,
        None => {
            tracing::warn!(session_id, "Cannot pull session: backend has cwd=null");
            return Ok(PullResult::NotFound);
        }
    };

    let info = crate::session::info::Info {
        id: agent_client_protocol::SessionId::new(std::sync::Arc::from(session_id)),
        cwd: cwd.clone(),
    };
    let dir = crate::session::persistence::session_dir(&info);
    // Create the owner-only `<encoded-cwd>` dir up front (best-effort)
    if let Err(e) = crate::util::grok_home::ensure_sessions_cwd_dir(cwd) {
        tracing::warn!(?e, "failed to ensure sessions cwd dir for pulled session");
    }

    let num_messages = hydrate::write_to_dir(&dir, &loaded)?;

    tracing::info!(session_id, %cwd, num_messages, "Pulled session from backend");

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

    /// Write all session files to `dir`.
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

        crate::util::grok_home::create_dir_all_owner_only(dir).map_err(|e| io_err(dir, e))?;

        let num_messages = loaded.messages.as_ref().map_or(0, |m| m.len());
        let mut num_chat_messages = 0;

        if let Some(ref messages) = loaded.messages {
            write_updates(dir, messages)?;
            // `.items` is the count of the cache that ends up on disk: a rebuild refused
            // by the A-26 discovery guard (apex-waj.21 WAJ21R2-01) leaves the previous
            // cache standing and says so on its own `tracing::error!` line.
            num_chat_messages = crate::session::storage::chat_rebuild::rebuild_chat_history(dir)
                .map_err(|e| io_err(dir, e))?
                .items;
        }

        write_summary(dir, &info, remote, num_messages, num_chat_messages)?;
        write_remote_origin_marker(dir);

        Ok(num_messages)
    }

    fn write_summary(
        dir: &Path,
        info: &Info,
        remote: &SessionInfo,
        num_messages: usize,
        num_chat_messages: usize,
    ) -> Result<(), BackendError> {
        let meta = remote.metadata.as_ref();

        let model_id = meta
            .and_then(|m| m.get("modelId"))
            .and_then(|v| v.as_str())
            .map(agent_client_protocol::ModelId::new)
            .unwrap_or_else(default_model_id);

        let parent_session_id = meta
            .and_then(|m| m.get("parentSessionId"))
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
        // Only adopt a parseable native form latch; absent or malformed falls back to None (pre-port semantics).
        let native_form_latch = meta
            .and_then(|m| m.get("nativeFormLatch").or_else(|| m.get("native_form_latch")))
            .and_then(|v| {
                serde_json::from_value::<crate::session::persistence::NativeFormLatch>(v.clone())
                    .ok()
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
            num_chat_messages,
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
            native_form_latch,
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

        let json = serde_json::to_string_pretty(&summary)?;
        write_file(&dir.join(SUMMARY_FILE), json.as_bytes())
    }

    /// Convert backend JSON-RPC messages to local updates.jsonl (replayable methods only).
    pub(super) fn write_updates(
        dir: &Path,
        messages: &[LoadedMessage],
    ) -> Result<(), BackendError> {
        use std::io::Write;

        let path = dir.join(UPDATES_FILE);
        let file = std::fs::File::create(&path).map_err(|e| io_err(&path, e))?;
        let mut w = std::io::BufWriter::new(file);

        for msg in messages {
            let parsed = match serde_json::from_str::<serde_json::Value>(&msg.content) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if !is_session_update(&parsed) {
                continue;
            }
            if let Some(line) = to_envelope_line(&parsed) {
                let _ = w.write_all(line.as_bytes());
                let _ = w.write_all(b"\n");
            }
        }

        w.flush().map_err(|e| io_err(&path, e))
    }

    fn write_remote_origin_marker(dir: &Path) {
        let _ = std::fs::write(
            dir.join(".remote_origin"),
            format!("pulled_at={}\n", chrono::Utc::now().to_rfc3339()),
        );
    }

    /// Replayable JSON-RPC methods (excludes metadata like `prompt_complete`).
    const REPLAYABLE_METHODS: &[&str] = &["session/update", "_x.ai/session/update"];

    fn is_session_update(json_rpc: &serde_json::Value) -> bool {
        json_rpc
            .get("method")
            .and_then(|v| v.as_str())
            .is_some_and(|m| REPLAYABLE_METHODS.contains(&m))
    }

    fn to_envelope_line(json_rpc: &serde_json::Value) -> Option<String> {
        let method = json_rpc.get("method").and_then(|v| v.as_str())?;
        let params = json_rpc.get("params").cloned().unwrap_or_default();

        serde_json::to_string(&serde_json::json!({
            "timestamp": 0u64,
            "method": method,
            "params": params,
        }))
        .ok()
    }

    fn parse_rfc3339_or_now(s: Option<&str>) -> chrono::DateTime<chrono::Utc> {
        s.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(chrono::Utc::now)
    }

    fn write_file(path: &Path, data: &[u8]) -> Result<(), BackendError> {
        std::fs::write(path, data).map_err(|e| io_err(path, e))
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
mod tests {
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
        let dir = home.path().join("session-dir");
        super::hydrate::write_to_dir(&dir, &data).unwrap();

        let summary: crate::session::persistence::Summary =
            serde_json::from_slice(&std::fs::read(dir.join("summary.json")).unwrap()).unwrap();
        assert_eq!(summary.session_kind.as_deref(), Some("worktree"));
        assert_eq!(summary.worktree_label.as_deref(), Some("fix-bug"));
        assert!(summary.source_workspace_dir.is_none());
    }

    #[test]
    fn hydrate_writes_valid_updates_jsonl() {
        let tmp = tempfile::TempDir::new().unwrap();
        let messages = vec![
            LoadedMessage {
                id: "1".into(),
                content: r#"{"method":"session/update","params":{"update":"hello"}}"#.into(),
                timestamp: None,
            },
            LoadedMessage {
                id: "2".into(),
                content: r#"{"method":"session/update","params":{"update":"world"}}"#.into(),
                timestamp: None,
            },
        ];

        super::hydrate::write_updates(tmp.path(), &messages).unwrap();

        let content = std::fs::read_to_string(tmp.path().join("updates.jsonl")).unwrap();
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
            assert!(
                v.pointer("/params")
                    .unwrap_or(&serde_json::Value::Null)
                    .is_object()
            );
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
        let dir = tmp.path().join("session");
        super::hydrate::write_to_dir(&dir, &data).unwrap();

        #[cfg(unix)]
        assert_eq!(
            crate::test_support::unix_mode(&dir),
            0o700,
            "hydrated session dir must be owner-only"
        );

        let chat = std::fs::read_to_string(dir.join("chat_history.jsonl")).unwrap();
        let items: Vec<crate::sampling::ConversationItem> = chat
            .lines()
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();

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
        super::hydrate::write_to_dir(tmp.path(), &data).unwrap();

        let chat = std::fs::read_to_string(tmp.path().join("chat_history.jsonl")).unwrap();
        let items: Vec<crate::sampling::ConversationItem> = chat
            .lines()
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();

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

    #[test]
    fn hydrate_skips_invalid_messages() {
        let tmp = tempfile::TempDir::new().unwrap();
        let messages = vec![
            LoadedMessage {
                id: "1".into(),
                content: r#"{"method":"session/update","params":{}}"#.into(),
                timestamp: None,
            },
            LoadedMessage {
                id: "bad".into(),
                content: "not valid json".into(),
                timestamp: None,
            },
            LoadedMessage {
                id: "3".into(),
                content: r#"{"method":"session/update","params":{"x":1}}"#.into(),
                timestamp: None,
            },
        ];

        super::hydrate::write_updates(tmp.path(), &messages).unwrap();

        let content = std::fs::read_to_string(tmp.path().join("updates.jsonl")).unwrap();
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
        super::hydrate::write_to_dir(tmp.path(), &data).unwrap();
        let json = std::fs::read_to_string(tmp.path().join("summary.json")).unwrap();
        serde_json::from_str(&json).unwrap()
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
        let meta = ExportedMetadata::from_summary(&summary);
        let json = serde_json::to_value(&meta).unwrap();
        let pulled = hydrate_summary(meta.title.as_deref(), Some(json));
        assert_eq!(pulled.manual_title_opt().as_deref(), Some("Pinned hop"));
        assert_eq!(pulled.display_title(), "Pinned hop");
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

    fn item_kinds(items: &[crate::sampling::ConversationItem]) -> Vec<&'static str> {
        use crate::sampling::ConversationItem;
        items
            .iter()
            .map(|item| match item {
                ConversationItem::System(_) => "System",
                ConversationItem::User(_) => "User",
                ConversationItem::Assistant(_) => "Assistant",
                ConversationItem::ToolResult(_) => "ToolResult",
                ConversationItem::BackendToolCall(_) => "BackendToolCall",
                ConversationItem::Reasoning(_) => "Reasoning",
                ConversationItem::Discovery { .. } => "Discovery",
            })
            .collect()
    }

    fn build_load_response(
        exported: crate::session::export::ExportedSession,
    ) -> crate::remote::client::LoadDataResponse {
        let metadata = serde_json::to_value(&exported.metadata).unwrap();
        let messages = exported
            .messages
            .into_iter()
            .enumerate()
            .map(|(idx, msg)| LoadedMessage {
                id: format!("msg-{idx}"),
                content: msg.content,
                timestamp: msg.timestamp,
            })
            .collect();
        crate::remote::client::LoadDataResponse {
            messages: Some(messages),
            session: Some(crate::remote::client::SessionInfo {
                session_id: exported.session_id,
                title: exported.metadata.title,
                cwd: Some(exported.metadata.cwd),
                status: Some("active".into()),
                created_at: exported.metadata.created_at,
                updated_at: exported.metadata.updated_at,
                metadata: Some(metadata),
            }),
        }
    }

    #[test]
    fn kpu4_f2b_pull_after_switch_drop_stays_inactive() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, PullTestSession,
        };
        use crate::session::export::{ExportedMetadata, ExportedSession};
        use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
        use xai_grok_sampling_types::ApiBackend;
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
            Inactive, Selected,
        };
        use xai_grok_test_support::MockInferenceServer;

        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(|| {
                pull_latch_helpers::current_thread_local(async {
                    let server = MockInferenceServer::start().await.expect("mock server");
                    server.enqueue_response(
                        "/v1/messages",
                        pull_latch_helpers::messages_discovery_pair_sse("f2b seed search"),
                    );
                    server.enqueue_response(
                        "/v1/messages",
                        pull_latch_helpers::messages_stop_sse("f2b inactive d2"),
                    );

                    let session = PullTestSession::new_stale(&server).await;
                    session
                        .actor()
                        .chat_state_handle
                        .push_user_message_and_ack(ConversationItem::system("f2b system prompt"))
                        .await;

                    // Turn 1: Selected Messages search writes a server-kind Discovery.
                    pull_latch_helpers::reset_selection_counts();
                    let t1 = pull_latch_helpers::run_prompt(
                        session.actor(),
                        "kpu4 f2b seed",
                        "kpu4-f2b-seed",
                    )
                    .await;
                    pull_latch_helpers::assert_turn_ok(&t1, "f2b seed sends");
                    assert_eq!(
                        pull_latch_helpers::last_primary_requirement(),
                        Some(Selected),
                        "f2b turn 1 must settle Selected"
                    );
                    assert!(
                        session
                            .actor()
                            .chat_state_handle
                            .get_conversation()
                            .await
                            .iter()
                            .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                        "f2b turn 1 must record Discovery"
                    );

                    // Turn 2: Inactive carrying Discovery sets live d2_sent_since_cut = true.
                    pull_latch_helpers::set_bridge_only(session.actor()).await;
                    pull_latch_helpers::reset_selection_counts();
                    let t2 = pull_latch_helpers::run_prompt(
                        session.actor(),
                        "kpu4 f2b inactive",
                        "kpu4-f2b-inactive",
                    )
                    .await;
                    pull_latch_helpers::assert_turn_ok(&t2, "f2b inactive sends");
                    assert_eq!(
                        pull_latch_helpers::last_primary_requirement(),
                        Some(Inactive),
                        "f2b turn 2 must settle Inactive"
                    );
                    assert!(
                        session.actor().native_form_latch.lock().d2_sent_since_cut,
                        "f2b turn 2 must set live d2_sent_since_cut"
                    );

                    let before_switch_kinds =
                        item_kinds(&session.actor().chat_state_handle.get_conversation().await);

                    // Cross-backend switch drop: Messages -> Responses -> Messages.
                    pull_latch_helpers::restore_searchable_tools(session.actor()).await;
                    pull_latch_helpers::switch_to_backend(
                        session.actor(),
                        "gpt-5.4",
                        ApiBackend::Responses,
                        false,
                        &server.url(),
                    )
                    .await;
                    pull_latch_helpers::switch_to_backend(
                        session.actor(),
                        "test",
                        ApiBackend::Messages,
                        true,
                        &server.url(),
                    )
                    .await;

                    let after_switch_conv = session.actor().chat_state_handle.get_conversation().await;
                    let after_switch_kinds = item_kinds(&after_switch_conv);
                    assert!(
                        !after_switch_conv
                            .iter()
                            .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                        "cross-backend switch drop must remove Discovery"
                    );
                    assert!(
                        session.actor().native_form_latch.lock().d2_sent_since_cut,
                        "live latch must remain true after switch drop"
                    );

                    // Step 2: Flush, export, hydrate into a fresh directory, load, and resume.
                    let live_latch = *session.actor().native_form_latch.lock();
                    let info = session.actor().session_info.clone();
                    session.flush_persistence().await;

                    let persisted =
                        JsonlStorageAdapter::with_explicit_session_dir(session.dir_path().to_path_buf())
                            .load_session(&info)
                            .await
                            .unwrap();
                    assert_eq!(
                        persisted.summary.native_form_latch,
                        Some(live_latch),
                        "persisted summary must carry live latch"
                    );

                    let exported = ExportedSession::from_persisted_data(&info, &persisted);
                    assert_eq!(
                        serde_json::to_value(&exported.metadata).unwrap(),
                        serde_json::to_value(&ExportedMetadata::from_summary(&persisted.summary))
                            .unwrap()
                    );
                    let load_response = build_load_response(exported);

                    drop(session);
                    tokio::task::yield_now().await;

                    let fresh_dir = tempfile::tempdir().unwrap();
                    super::hydrate::write_to_dir(fresh_dir.path(), &load_response).unwrap();
                    let hydrated =
                        JsonlStorageAdapter::with_explicit_session_dir(fresh_dir.path().to_path_buf())
                            .load_session(&info)
                            .await
                            .unwrap();
                    let after_hydrate_kinds = item_kinds(&hydrated.chat_history);
                    let hydrated_has_discovery = hydrated
                        .chat_history
                        .iter()
                        .any(|item| matches!(item, ConversationItem::Discovery { .. }));

                    let resumed = PullTestSession::resume_from_dir(&server, fresh_dir, info).await;

                    // Step 3: Next Messages turn on the pulled/resumed copy must stay Inactive.
                    server.enqueue_response(
                        "/v1/messages",
                        pull_latch_helpers::messages_stop_sse("f2b pulled turn"),
                    );
                    pull_latch_helpers::reset_selection_counts();
                    let pulled_turn = pull_latch_helpers::run_prompt(
                        resumed.actor(),
                        "kpu4 f2b pulled turn",
                        "kpu4-f2b-pulled",
                    )
                    .await;
                    pull_latch_helpers::assert_turn_ok(&pulled_turn, "f2b pulled turn sends");

                    let pulled_requirement = pull_latch_helpers::last_primary_requirement();
                    println!(
                        "KPU4_F2B_DIAG before_switch={before_switch_kinds:?} after_switch={after_switch_kinds:?} after_hydrate={after_hydrate_kinds:?} hydrated_has_discovery={hydrated_has_discovery} hydrated_native_form_latch={:?} pulled_requirement={pulled_requirement:?}",
                        hydrated.summary.native_form_latch
                    );

                    assert_eq!(
                        pulled_requirement,
                        Some(Inactive),
                        "KPU4_F2B_PULL_AFTER_SWITCH_DROP_STAYS_INACTIVE: pulled session after switch drop must settle Inactive"
                    );
                    assert_eq!(
                        hydrated.summary.native_form_latch,
                        Some(live_latch),
                        "hydrated summary.json must preserve native_form_latch"
                    );
                    assert!(live_latch.d2_sent_since_cut);

                    // One compaction clears the latch so the following turn is Selected.
                    pull_latch_helpers::run_compact_ok(resumed.actor(), &server).await;
                    server.enqueue_response(
                        "/v1/messages",
                        pull_latch_helpers::messages_stop_sse("f2b post compact"),
                    );
                    pull_latch_helpers::reset_selection_counts();
                    let post_compact = pull_latch_helpers::run_prompt(
                        resumed.actor(),
                        "kpu4 f2b post compact",
                        "kpu4-f2b-compact",
                    )
                    .await;
                    pull_latch_helpers::assert_turn_ok(&post_compact, "f2b post compact sends");
                    assert_eq!(
                        pull_latch_helpers::last_primary_requirement(),
                        Some(Selected),
                        "KPU4_F2B_PULL_COMPACT_CLEARS_LATCH: turn after compaction must settle Selected"
                    );
                });
            });
        });
    }

    #[test]
    fn kpu4_f2b_pull_without_discovery_stays_selected() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, PullTestSession,
        };
        use crate::session::export::{ExportedMetadata, ExportedSession};
        use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected;
        use xai_grok_test_support::MockInferenceServer;

        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(|| {
                pull_latch_helpers::current_thread_local(async {
                    let server = MockInferenceServer::start().await.expect("mock server");
                    server.enqueue_response(
                        "/v1/messages",
                        pull_latch_helpers::messages_stop_sse("f2b ctrl t1"),
                    );
                    server.enqueue_response(
                        "/v1/messages",
                        pull_latch_helpers::messages_stop_sse("f2b ctrl t2"),
                    );

                    let session = PullTestSession::new_stale(&server).await;
                    session
                        .actor()
                        .chat_state_handle
                        .push_user_message_and_ack(ConversationItem::system(
                            "f2b ctrl system prompt",
                        ))
                        .await;

                    pull_latch_helpers::reset_selection_counts();
                    let t1 = pull_latch_helpers::run_prompt(
                        session.actor(),
                        "kpu4 f2b ctrl t1",
                        "kpu4-f2b-ctrl-1",
                    )
                    .await;
                    pull_latch_helpers::assert_turn_ok(&t1, "f2b ctrl t1 sends");
                    assert_eq!(
                        pull_latch_helpers::last_primary_requirement(),
                        Some(Selected),
                        "ctrl turn 1 must settle Selected"
                    );
                    assert!(
                        !session.actor().native_form_latch.lock().d2_sent_since_cut,
                        "ctrl session without Discovery must keep d2_sent_since_cut = false"
                    );

                    let info = session.actor().session_info.clone();
                    session.flush_persistence().await;
                    let persisted =
                        JsonlStorageAdapter::with_explicit_session_dir(session.dir_path().to_path_buf())
                            .load_session(&info)
                            .await
                            .unwrap();
                    let exported = ExportedSession::from_persisted_data(&info, &persisted);
                    assert_eq!(
                        serde_json::to_value(&exported.metadata).unwrap(),
                        serde_json::to_value(&ExportedMetadata::from_summary(&persisted.summary))
                            .unwrap()
                    );
                    let load_response = build_load_response(exported);

                    drop(session);
                    tokio::task::yield_now().await;

                    let fresh_dir = tempfile::tempdir().unwrap();
                    super::hydrate::write_to_dir(fresh_dir.path(), &load_response).unwrap();
                    let _hydrated =
                        JsonlStorageAdapter::with_explicit_session_dir(fresh_dir.path().to_path_buf())
                            .load_session(&info)
                            .await
                            .unwrap();
                    let resumed = PullTestSession::resume_from_dir(&server, fresh_dir, info).await;

                    pull_latch_helpers::reset_selection_counts();
                    let t2 = pull_latch_helpers::run_prompt(
                        resumed.actor(),
                        "kpu4 f2b ctrl t2",
                        "kpu4-f2b-ctrl-2",
                    )
                    .await;
                    pull_latch_helpers::assert_turn_ok(&t2, "f2b ctrl t2 sends");
                    assert_eq!(
                        pull_latch_helpers::last_primary_requirement(),
                        Some(Selected),
                        "KPU4_F2B_PULL_NO_DISCOVERY_SELECTED: pulled control session without Discovery must settle Selected"
                    );
                });
            });
        });
    }

    #[test]
    fn hydrate_round_trips_native_form_latch_from_export_and_handles_absent_or_malformed() {
        use crate::session::export::ExportedMetadata;
        use crate::session::info::Info;
        use crate::session::persistence::{NativeFormLatch, Summary};

        let info = Info {
            id: agent_client_protocol::SessionId::new("latch-round-trip"),
            cwd: "/tmp".into(),
        };

        // Latched round-trip through ExportedMetadata::from_summary + write_to_dir.
        let mut latched_summary =
            Summary::new(&info, agent_client_protocol::ModelId::new("test-model")).unwrap();
        let latched = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: Some(3),
        };
        latched_summary.native_form_latch = Some(latched);
        let latched_json =
            serde_json::to_value(ExportedMetadata::from_summary(&latched_summary)).unwrap();
        assert_eq!(
            hydrate_summary(None, Some(latched_json)).native_form_latch,
            Some(latched)
        );

        // Post-port clear round-trip (Some(false, None) must stay Some rather than collapsing to None).
        let mut clear_summary =
            Summary::new(&info, agent_client_protocol::ModelId::new("test-model")).unwrap();
        let clear = NativeFormLatch {
            d2_sent_since_cut: false,
            thinking_cut_after_item: None,
        };
        clear_summary.native_form_latch = Some(clear);
        let clear_json =
            serde_json::to_value(ExportedMetadata::from_summary(&clear_summary)).unwrap();
        assert_eq!(
            hydrate_summary(None, Some(clear_json)).native_form_latch,
            Some(clear)
        );

        // Snake-case fallback also parses.
        assert_eq!(
            hydrate_summary(
                None,
                Some(serde_json::json!({
                    "native_form_latch": { "d2_sent_since_cut": true }
                })),
            )
            .native_form_latch,
            Some(NativeFormLatch {
                d2_sent_since_cut: true,
                thinking_cut_after_item: None,
            })
        );

        // Absent or null metadata/key falls back to None.
        assert_eq!(hydrate_summary(None, None).native_form_latch, None);
        assert_eq!(
            hydrate_summary(None, Some(serde_json::json!({}))).native_form_latch,
            None
        );
        assert_eq!(
            hydrate_summary(None, Some(serde_json::json!({ "nativeFormLatch": null })))
                .native_form_latch,
            None
        );

        // Malformed values fall back to None without panicking.
        for bad in [
            serde_json::json!({ "nativeFormLatch": "bad" }),
            serde_json::json!({ "nativeFormLatch": 42 }),
            serde_json::json!({ "nativeFormLatch": { "d2_sent_since_cut": "yes" } }),
            serde_json::json!({ "nativeFormLatch": { "thinking_cut_after_item": -1 } }),
        ] {
            assert_eq!(
                hydrate_summary(None, Some(bad.clone())).native_form_latch,
                None,
                "malformed nativeFormLatch must yield None: {bad}"
            );
        }
    }
}
