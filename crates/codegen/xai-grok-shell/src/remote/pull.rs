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
    #[cfg(test)]
    let ensure_cwd_res = crate::util::grok_home::ensure_sessions_cwd_dir_in(
        &crate::session::persistence::effective_grok_home(),
        cwd,
    );
    #[cfg(not(test))]
    let ensure_cwd_res = crate::util::grok_home::ensure_sessions_cwd_dir(cwd);
    if let Err(e) = ensure_cwd_res {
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
        // A malformed value is kept raw (P1) so the next metadata write echoes it back rather than erasing it.
        let remote_latch = meta
            .and_then(|m| m.get("nativeFormLatch").or_else(|| m.get("native_form_latch")))
            .filter(|v| !v.is_null());
        let native_form_latch = remote_latch.and_then(|v| {
            serde_json::from_value::<crate::session::persistence::NativeFormLatch>(v.clone()).ok()
        });
        let native_form_latch_raw = native_form_latch
            .is_none()
            .then(|| remote_latch.cloned())
            .flatten();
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
            native_form_latch_raw,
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

    #[derive(Clone, Debug)]
    struct RecordedSaveCall {
        session_id: String,
        #[allow(dead_code)]
        messages_len: usize,
        metadata: Option<serde_json::Value>,
    }

    #[derive(Clone, Debug)]
    struct RecordedUpsertCall {
        session_id: String,
        request: crate::remote::client::UpsertSessionRequest,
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

    /// A backend write route the latch replace-safety tests can hold.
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
                request: req.clone(),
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
                messages_len: req.messages.len(),
                metadata: req.metadata.clone(),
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

        async fn wait_for_upserts(&self, session_id: &str, expected_count: usize) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let notified = self.state.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let count = {
                    let inner = self.state.inner.lock().unwrap();
                    inner
                        .upsert_calls
                        .iter()
                        .filter(|c| c.session_id == session_id)
                        .count()
                };
                if count >= expected_count {
                    return;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for {expected_count} upsert_calls for {session_id} (saw {count})"
                );
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(remaining) => {
                        let final_count = self
                            .state
                            .inner
                            .lock()
                            .unwrap()
                            .upsert_calls
                            .iter()
                            .filter(|c| c.session_id == session_id)
                            .count();
                        assert!(
                            final_count >= expected_count,
                            "timed out waiting for {expected_count} upsert_calls for {session_id} (saw {final_count})"
                        );
                        return;
                    }
                }
            }
        }

        fn last_save_latch(&self, session_id: &str) -> Option<serde_json::Value> {
            let inner = self.state.inner.lock().unwrap();
            inner
                .save_calls
                .iter()
                .rev()
                .find(|c| c.session_id == session_id)
                .and_then(|c| c.metadata.as_ref())
                .and_then(|m| {
                    m.get("nativeFormLatch")
                        .or_else(|| m.get("native_form_latch"))
                        .cloned()
                })
        }

        fn last_upsert_latch(&self, session_id: &str) -> Option<serde_json::Value> {
            let inner = self.state.inner.lock().unwrap();
            inner
                .upsert_calls
                .iter()
                .rev()
                .find(|c| c.session_id == session_id)
                .and_then(|c| c.request.session.metadata.as_ref())
                .and_then(|m| {
                    m.get("nativeFormLatch")
                        .or_else(|| m.get("native_form_latch"))
                        .cloned()
                })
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

        /// Whether `GET /sessions/{id}/data` would still find the session row.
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

        /// The nativeFormLatch of every metadata-bearing save and upsert for `session_id`, skipping the first
        /// `saves_before` saves and `upserts_before` upserts; `None` entries mean the field was omitted.
        pub(crate) fn metadata_latches_since(
            &self,
            session_id: &str,
            saves_before: usize,
            upserts_before: usize,
        ) -> (Vec<Option<serde_json::Value>>, Vec<Option<serde_json::Value>>) {
            let latch_of = |m: &serde_json::Value| {
                m.get("nativeFormLatch")
                    .or_else(|| m.get("native_form_latch"))
                    .cloned()
            };
            let inner = self.state.inner.lock().unwrap();
            let saves = inner
                .save_calls
                .iter()
                .filter(|c| c.session_id == session_id)
                .skip(saves_before)
                .filter_map(|c| c.metadata.as_ref().map(latch_of))
                .collect();
            let upserts = inner
                .upsert_calls
                .iter()
                .filter(|c| c.session_id == session_id)
                .skip(upserts_before)
                .filter_map(|c| c.request.session.metadata.as_ref().map(latch_of))
                .collect();
            (saves, upserts)
        }

        pub(crate) fn stored_latch(&self, session_id: &str) -> Option<serde_json::Value> {
            let inner = self.state.inner.lock().unwrap();
            inner
                .sessions
                .get(session_id)
                .and_then(|s| s.info.as_ref())
                .and_then(|i| i.metadata.as_ref())
                .and_then(|m| {
                    m.get("nativeFormLatch")
                        .or_else(|| m.get("native_form_latch"))
                        .cloned()
                })
        }
    }

    #[test]
    #[serial_test::serial]
    fn kpu4_c3_writeback_unlatched_control_stays_selected() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, WritebackPullTestSession,
        };
        use crate::session::info::Info;
        use crate::session::persistence::{
            NativeFormLatch, TestGrokHomeGuard,
        };
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected;
        use xai_grok_test_support::MockInferenceServer;

        let _canary = pull_latch_helpers::RealHomeCanary::arm();
        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(move || {
                pull_latch_helpers::guarded_current_thread_local(async move {
                    let info = Info {
                        id: agent_client_protocol::SessionId::new("kpu4-c3-ctrl"),
                        cwd: "/tmp".into(),
                    };
                    let mock_backend = MockBackendServer::start().await;
                    let _backend_guard =
                        crate::remote::client::TestBackendBaseUrlGuard::set(mock_backend.url());
                    let parent_home = tempfile::tempdir().unwrap();
                    let pull_home = tempfile::tempdir().unwrap();

                    {
                        let _home_guard = TestGrokHomeGuard::set(parent_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3 ctrl t1"),
                        );
                        let session = WritebackPullTestSession::open_new(
                            &server,
                            auth_manager,
                            info.clone(),
                        )
                        .await;
                        session
                            .actor()
                            .chat_state_handle
                            .push_user_message_and_ack(ConversationItem::system(
                                "c3 ctrl system prompt",
                            ))
                            .await;

                        pull_latch_helpers::reset_selection_counts();
                        let t1 = pull_latch_helpers::run_prompt(
                            session.actor(),
                            "kpu4 c3 ctrl t1",
                            "kpu4-c3-ctrl-1",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t1, "c3 ctrl t1 sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Selected),
                            "unlatched writeback control turn 1 must settle Selected"
                        );
                        assert!(
                            !session.actor().native_form_latch.lock().d2_sent_since_cut,
                            "unlatched control must keep d2_sent_since_cut = false"
                        );

                        session.flush_persistence().await;
                        mock_backend.wait_for_upserts(&info.id.0, 1).await;
                        session.shutdown_in(parent_home.path()).await;
                    }

                    let pushed_latch = mock_backend.last_save_latch(&info.id.0);
                    let stored_latch = mock_backend.stored_latch(&info.id.0);
                    assert_eq!(
                        pushed_latch
                            .as_ref()
                            .and_then(|v| v.get("d2_sent_since_cut"))
                            .and_then(|v| v.as_bool()),
                        Some(false),
                        "unlatched control must push d2_sent_since_cut=false, got {pushed_latch:?}"
                    );
                    assert_eq!(stored_latch, pushed_latch);

                    {
                        let _home_guard = TestGrokHomeGuard::set(pull_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3 ctrl t2"),
                        );
                        let (resumed, hydrated_summary) =
                            WritebackPullTestSession::pull_and_resume(
                                &server,
                                auth_manager,
                                info,
                                mock_backend.url(),
                            )
                            .await;
                        assert_eq!(
                            hydrated_summary.native_form_latch,
                            Some(NativeFormLatch {
                                d2_sent_since_cut: false,
                                thinking_cut_after_item: None,
                            })
                        );

                        pull_latch_helpers::reset_selection_counts();
                        let t2 = pull_latch_helpers::run_prompt(
                            resumed.actor(),
                            "kpu4 c3 ctrl t2",
                            "kpu4-c3-ctrl-2",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t2, "c3 ctrl t2 sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Selected),
                            "unlatched writeback control pulled copy must settle Selected"
                        );
                        resumed.shutdown_in(pull_home.path()).await;
                    }
                });
            });
        });
    }

    #[test]
    #[serial_test::serial]
    fn kpu4_c3_a_writeback_switch_drop_pushed_latch_stays_inactive() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, WritebackPullTestSession,
        };
        use crate::session::info::Info;
        use crate::session::persistence::TestGrokHomeGuard;
        use xai_grok_sampling_types::ApiBackend;
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
            Inactive, Selected,
        };
        use xai_grok_test_support::MockInferenceServer;

        let _canary = pull_latch_helpers::RealHomeCanary::arm();
        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(move || {
                pull_latch_helpers::guarded_current_thread_local(async move {
                    let info = Info {
                        id: agent_client_protocol::SessionId::new("kpu4-c3-a"),
                        cwd: "/tmp".into(),
                    };
                    let mock_backend = MockBackendServer::start().await;
                    let _backend_guard =
                        crate::remote::client::TestBackendBaseUrlGuard::set(mock_backend.url());
                    let parent_home = tempfile::tempdir().unwrap();
                    let pull_home = tempfile::tempdir().unwrap();

                    let live_latch = {
                        let _home_guard = TestGrokHomeGuard::set(parent_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_discovery_pair_sse("c3a seed search"),
                        );
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3a inactive d2"),
                        );

                        let session = WritebackPullTestSession::open_new(
                            &server,
                            auth_manager,
                            info.clone(),
                        )
                        .await;
                        session
                            .actor()
                            .chat_state_handle
                            .push_user_message_and_ack(ConversationItem::system(
                                "c3a system prompt",
                            ))
                            .await;

                        pull_latch_helpers::reset_selection_counts();
                        let t1 = pull_latch_helpers::run_prompt(
                            session.actor(),
                            "kpu4 c3a seed",
                            "kpu4-c3a-seed",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t1, "c3a seed sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Selected),
                            "c3a turn 1 must settle Selected"
                        );
                        assert!(
                            session
                                .actor()
                                .chat_state_handle
                                .get_conversation()
                                .await
                                .iter()
                                .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                            "c3a turn 1 must record Discovery"
                        );

                        pull_latch_helpers::set_bridge_only(session.actor()).await;
                        pull_latch_helpers::reset_selection_counts();
                        let t2 = pull_latch_helpers::run_prompt(
                            session.actor(),
                            "kpu4 c3a inactive",
                            "kpu4-c3a-inactive",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t2, "c3a inactive sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Inactive),
                            "c3a turn 2 must settle Inactive"
                        );
                        assert!(
                            session.actor().native_form_latch.lock().d2_sent_since_cut,
                            "c3a turn 2 must set live d2_sent_since_cut"
                        );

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
                        assert!(
                            !session
                                .actor()
                                .chat_state_handle
                                .get_conversation()
                                .await
                                .iter()
                                .any(|item| matches!(item, ConversationItem::Discovery { .. })),
                            "cross-backend switch drop must remove Discovery"
                        );
                        assert!(session.actor().native_form_latch.lock().d2_sent_since_cut);

                        let live_latch = *session.actor().native_form_latch.lock();
                        session.queue_acp_update("c3a post-switch flush");
                        session.flush_persistence().await;
                        mock_backend.wait_for_upserts(&info.id.0, 1).await;
                        session.shutdown_in(parent_home.path()).await;
                        live_latch
                    };

                    let pushed_latch = mock_backend.last_save_latch(&info.id.0);
                    let stored_latch = mock_backend.stored_latch(&info.id.0);

                    let (hydrated_latch, pulled_req, pulled_turn, post_compact_req) = {
                        let _home_guard = TestGrokHomeGuard::set(pull_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        let (resumed, hydrated_summary) =
                            WritebackPullTestSession::pull_and_resume(
                                &server,
                                auth_manager,
                                info,
                                mock_backend.url(),
                            )
                            .await;
                        let hydrated_latch = hydrated_summary.native_form_latch;

                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3a pulled turn"),
                        );
                        pull_latch_helpers::reset_selection_counts();
                        let pulled_turn = pull_latch_helpers::run_prompt(
                            resumed.actor(),
                            "kpu4 c3a pulled",
                            "kpu4-c3a-pulled",
                        )
                        .await;
                        let pulled_req = pull_latch_helpers::last_primary_requirement();

                        let post_compact_req = if pulled_turn.is_ok() {
                            pull_latch_helpers::run_compact_ok(resumed.actor(), &server).await;
                            server.enqueue_response(
                                "/v1/messages",
                                pull_latch_helpers::messages_stop_sse("c3a post compact"),
                            );
                            pull_latch_helpers::reset_selection_counts();
                            let post_compact = pull_latch_helpers::run_prompt(
                                resumed.actor(),
                                "kpu4 c3a post compact",
                                "kpu4-c3a-compact",
                            )
                            .await;
                            pull_latch_helpers::assert_turn_ok(
                                &post_compact,
                                "c3a post compact sends",
                            );
                            pull_latch_helpers::last_primary_requirement()
                        } else {
                            None
                        };
                        resumed.shutdown_in(pull_home.path()).await;
                        (hydrated_latch, pulled_req, pulled_turn, post_compact_req)
                    };

                    let pulled_err = pulled_turn.as_ref().err().map(|e| e.to_string());
                    println!(
                        "KPU4_C3_A_DIAG live_latch={live_latch:?} pushed_latch={pushed_latch:?} stored_latch={stored_latch:?} hydrated_latch={hydrated_latch:?} pulled_req={pulled_req:?} pulled_err={pulled_err:?} post_compact_req={post_compact_req:?}"
                    );

                    assert_eq!(
                        pushed_latch
                            .as_ref()
                            .and_then(|v| v.get("d2_sent_since_cut"))
                            .and_then(|v| v.as_bool()),
                        Some(true),
                        "pushed metadata must carry live d2_sent_since_cut=true, got {pushed_latch:?} (pulled_req={pulled_req:?})"
                    );
                    assert_eq!(
                        stored_latch
                            .as_ref()
                            .and_then(|v| v.get("d2_sent_since_cut"))
                            .and_then(|v| v.as_bool()),
                        Some(true),
                        "stored backend metadata must carry live d2_sent_since_cut=true, got {stored_latch:?}"
                    );
                    assert_eq!(
                        pulled_req,
                        Some(Inactive),
                        "pulled writeback session after switch drop must settle Inactive"
                    );
                    pull_latch_helpers::assert_turn_ok(&pulled_turn, "c3a pulled sends");
                    assert_eq!(
                        post_compact_req,
                        Some(Selected),
                        "c3a turn after compaction must settle Selected"
                    );
                });
            });
        });
    }

    #[test]
    #[serial_test::serial]
    fn kpu4_c3_b_writeback_no_switch_pushed_latch_stays_inactive() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, WritebackPullTestSession,
        };
        use crate::session::info::Info;
        use crate::session::persistence::TestGrokHomeGuard;
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
            Inactive, Selected,
        };
        use xai_grok_test_support::MockInferenceServer;

        let _canary = pull_latch_helpers::RealHomeCanary::arm();
        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(move || {
                pull_latch_helpers::guarded_current_thread_local(async move {
                    let info = Info {
                        id: agent_client_protocol::SessionId::new("kpu4-c3-b"),
                        cwd: "/tmp".into(),
                    };
                    let mock_backend = MockBackendServer::start().await;
                    let _backend_guard =
                        crate::remote::client::TestBackendBaseUrlGuard::set(mock_backend.url());
                    let parent_home = tempfile::tempdir().unwrap();
                    let pull_home = tempfile::tempdir().unwrap();

                    let live_latch = {
                        let _home_guard = TestGrokHomeGuard::set(parent_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_discovery_pair_sse("c3b seed search"),
                        );
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3b inactive d2"),
                        );

                        let session = WritebackPullTestSession::open_new(
                            &server,
                            auth_manager,
                            info.clone(),
                        )
                        .await;
                        session
                            .actor()
                            .chat_state_handle
                            .push_user_message_and_ack(ConversationItem::system(
                                "c3b system prompt",
                            ))
                            .await;

                        pull_latch_helpers::reset_selection_counts();
                        let t1 = pull_latch_helpers::run_prompt(
                            session.actor(),
                            "kpu4 c3b seed",
                            "kpu4-c3b-seed",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t1, "c3b seed sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Selected),
                            "c3b turn 1 must settle Selected"
                        );

                        pull_latch_helpers::set_bridge_only(session.actor()).await;
                        pull_latch_helpers::reset_selection_counts();
                        let t2 = pull_latch_helpers::run_prompt(
                            session.actor(),
                            "kpu4 c3b inactive",
                            "kpu4-c3b-inactive",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t2, "c3b inactive sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Inactive),
                            "c3b turn 2 must settle Inactive"
                        );
                        assert!(
                            session.actor().native_form_latch.lock().d2_sent_since_cut,
                            "c3b turn 2 must set live d2_sent_since_cut"
                        );

                        let live_latch = *session.actor().native_form_latch.lock();
                        session.flush_persistence().await;
                        mock_backend.wait_for_upserts(&info.id.0, 1).await;
                        session.shutdown_in(parent_home.path()).await;
                        live_latch
                    };

                    let pushed_latch = mock_backend.last_save_latch(&info.id.0);
                    let stored_latch = mock_backend.stored_latch(&info.id.0);

                    let (hydrated_latch, pulled_req, pulled_turn) = {
                        let _home_guard = TestGrokHomeGuard::set(pull_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        let (resumed, hydrated_summary) =
                            WritebackPullTestSession::pull_and_resume(
                                &server,
                                auth_manager,
                                info,
                                mock_backend.url(),
                            )
                            .await;
                        let hydrated_latch = hydrated_summary.native_form_latch;

                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3b pulled turn"),
                        );
                        pull_latch_helpers::reset_selection_counts();
                        let pulled_turn = pull_latch_helpers::run_prompt(
                            resumed.actor(),
                            "kpu4 c3b pulled",
                            "kpu4-c3b-pulled",
                        )
                        .await;
                        let pulled_req = pull_latch_helpers::last_primary_requirement();
                        resumed.shutdown_in(pull_home.path()).await;
                        (hydrated_latch, pulled_req, pulled_turn)
                    };

                    let pulled_err = pulled_turn.as_ref().err().map(|e| e.to_string());
                    println!(
                        "KPU4_C3_B_DIAG live_latch={live_latch:?} pushed_latch={pushed_latch:?} stored_latch={stored_latch:?} hydrated_latch={hydrated_latch:?} pulled_req={pulled_req:?} pulled_err={pulled_err:?}"
                    );

                    assert_eq!(
                        pulled_req,
                        Some(Inactive),
                        "pulled writeback session without switch must settle Inactive (pushed_latch={pushed_latch:?})"
                    );
                    pull_latch_helpers::assert_turn_ok(&pulled_turn, "c3b pulled sends");
                    assert_eq!(
                        pushed_latch
                            .as_ref()
                            .and_then(|v| v.get("d2_sent_since_cut"))
                            .and_then(|v| v.as_bool()),
                        Some(true),
                        "pushed metadata must carry live d2_sent_since_cut=true, got {pushed_latch:?}"
                    );
                });
            });
        });
    }

    #[test]
    #[serial_test::serial]
    fn kpu4_c3_b_legacy_cache_repull_reaches_a26_gate_stays_inactive() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, WritebackPullTestSession,
        };
        use crate::session::info::Info;
        use crate::session::persistence::TestGrokHomeGuard;
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
            Inactive, Selected,
        };
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
        use xai_grok_test_support::MockInferenceServer;

        let _canary = pull_latch_helpers::RealHomeCanary::arm();
        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(move || {
                pull_latch_helpers::guarded_current_thread_local(async move {
                    let info = Info {
                        id: agent_client_protocol::SessionId::new("kpu4-c3-b-legacy"),
                        cwd: "/tmp".into(),
                    };
                    let mock_backend = MockBackendServer::start().await;
                    let _backend_guard =
                        crate::remote::client::TestBackendBaseUrlGuard::set(mock_backend.url());
                    let parent_home = tempfile::tempdir().unwrap();
                    let pull_home = tempfile::tempdir().unwrap();

                    let live_latch = {
                        let _home_guard = TestGrokHomeGuard::set(parent_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_discovery_pair_sse("c3b legacy seed"),
                        );
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3b legacy inactive d2"),
                        );
                        let session = WritebackPullTestSession::open_new(
                            &server,
                            auth_manager,
                            info.clone(),
                        )
                        .await;
                        session
                            .actor()
                            .chat_state_handle
                            .push_user_message_and_ack(ConversationItem::system(
                                "c3b legacy system prompt",
                            ))
                            .await;

                        pull_latch_helpers::reset_selection_counts();
                        let t1 = pull_latch_helpers::run_prompt(
                            session.actor(),
                            "kpu4 c3b legacy seed",
                            "kpu4-c3b-legacy-seed",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t1, "c3b legacy seed sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Selected),
                            "c3b legacy turn 1 must settle Selected"
                        );

                        pull_latch_helpers::set_bridge_only(session.actor()).await;
                        pull_latch_helpers::reset_selection_counts();
                        let t2 = pull_latch_helpers::run_prompt(
                            session.actor(),
                            "kpu4 c3b legacy inactive",
                            "kpu4-c3b-legacy-inactive",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t2, "c3b legacy inactive sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Inactive),
                            "c3b legacy turn 2 must settle Inactive"
                        );
                        assert!(
                            session.actor().native_form_latch.lock().d2_sent_since_cut,
                            "c3b legacy turn 2 must set live d2_sent_since_cut"
                        );
                        let live_latch = *session.actor().native_form_latch.lock();
                        session.flush_persistence().await;
                        mock_backend.wait_for_upserts(&info.id.0, 1).await;
                        session.shutdown_in(parent_home.path()).await;
                        live_latch
                    };

                    let pushed_latch = mock_backend.last_save_latch(&info.id.0);

                    let _home_guard = TestGrokHomeGuard::set(pull_home.path());
                    let auth_dir = tempfile::tempdir().unwrap();
                    let auth_manager =
                        pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                    let client = crate::remote::BackendClient::with_base_url(mock_backend.url())
                        .with_auth_manager(auth_manager.clone());

                    let first = crate::remote::pull_session_to_local(&info.id.0, &client)
                        .await
                        .expect("first pull into a fresh dir");
                    let crate::remote::PullResult::Hydrated(pulled_info) = first else {
                        panic!("expected PullResult::Hydrated, got {first:?}");
                    };
                    let dir = crate::session::persistence::session_dir(&pulled_info);
                    assert!(
                        !dir.join("native_history").exists(),
                        "the first pull must leave no native-authority files, so the re-pull \
                         reaches the A-26 gate and not the native-authority guard"
                    );

                    let chat_path = dir.join("chat_history.jsonl");
                    let rebuilt = std::fs::read_to_string(&chat_path).expect("rebuilt cache");
                    let mut lines: Vec<String> = rebuilt
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(str::to_owned)
                        .collect();
                    let call = serde_json::json!({
                        "type": "tool_search_call",
                        "id": "tsc_c3b_legacy",
                        "call_id": "call_C3B_LEGACY",
                        "status": "completed",
                        "execution": "client",
                        "arguments": { "query": "crm order management", "limit": 8 }
                    });
                    let output = serde_json::json!({
                        "type": "tool_search_output",
                        "id": "tso_c3b_legacy",
                        "call_id": "call_C3B_LEGACY",
                        "status": "completed",
                        "execution": "client",
                        "tools": [{
                            "type": "namespace",
                            "name": "mcp__ratchet_fixture",
                            "tools": [{ "type": "function", "name": "crm_fixture_tool_00" }]
                        }]
                    });
                    let pair: Vec<String> = [call, output]
                        .into_iter()
                        .map(|raw| {
                            serde_json::to_string(&ConversationItem::Discovery {
                                item: ToolSearchItem::from_wire(raw)
                                    .expect("fixture is a tool_search item"),
                            })
                            .expect("discovery row serialises")
                        })
                        .collect();
                    let at = lines.len().min(1);
                    for (i, row) in pair.into_iter().enumerate() {
                        lines.insert(at + i, row);
                    }
                    let legacy = format!("{}\n", lines.join("\n"));
                    std::fs::write(&chat_path, &legacy).expect("write legacy cache");

                    let second = crate::remote::pull_session_to_local(&info.id.0, &client).await;
                    let second_err = second.as_ref().err().map(|e| e.to_string());
                    let cache_kept = std::fs::read_to_string(&chat_path).ok().as_deref()
                        == Some(legacy.as_str());

                    let server = MockInferenceServer::start().await.expect("mock server");
                    let (resumed, hydrated_summary) = WritebackPullTestSession::open_existing(
                        &server,
                        auth_manager,
                        pulled_info,
                        Some(&client),
                        true,
                    )
                    .await;
                    let hydrated_latch = hydrated_summary.native_form_latch;
                    let final_latch = *resumed.actor().native_form_latch.lock();

                    server.enqueue_response(
                        "/v1/messages",
                        pull_latch_helpers::messages_stop_sse("c3b legacy pulled turn"),
                    );
                    pull_latch_helpers::reset_selection_counts();
                    let pulled_turn = pull_latch_helpers::run_prompt(
                        resumed.actor(),
                        "kpu4 c3b legacy pulled",
                        "kpu4-c3b-legacy-pulled",
                    )
                    .await;
                    let pulled_req = pull_latch_helpers::last_primary_requirement();
                    resumed.shutdown_in(pull_home.path()).await;

                    let pulled_err = pulled_turn.as_ref().err().map(|e| e.to_string());
                    println!(
                        "KPU4_C3_B_LEGACY_DIAG live_latch={live_latch:?} pushed_latch={pushed_latch:?} second_pull_ok={} second_pull_err={second_err:?} a26_cache_kept={cache_kept} hydrated_latch={hydrated_latch:?} final_latch={final_latch:?} pulled_req={pulled_req:?} pulled_err={pulled_err:?}",
                        second.is_ok(),
                    );

                    assert!(
                        second.is_ok(),
                        "the re-pull over a legacy cache must succeed (not the native-authority guard): {second_err:?}"
                    );
                    assert!(
                        cache_kept,
                        "the A-26 gate must refuse to publish over the on-disk Discovery rows"
                    );
                    assert_eq!(
                        hydrated_latch.map(|latch| latch.d2_sent_since_cut),
                        Some(true),
                        "the pulled summary must carry the pushed latch d2_sent_since_cut=true; the \
                         client-kind Discovery row alone forces Inactive (switch_projection.rs:555-556), \
                         so only this assert makes the test latch-sensitive (hydrated_latch={hydrated_latch:?})"
                    );
                    pull_latch_helpers::assert_turn_ok(&pulled_turn, "c3b legacy pulled sends");
                    assert_eq!(
                        pulled_req,
                        Some(Inactive),
                        "a latched session re-pulled over a legacy cache must settle Inactive \
                         (pushed_latch={pushed_latch:?}, hydrated_latch={hydrated_latch:?})"
                    );
                });
            });
        });
    }

    #[test]
    #[serial_test::serial]
    fn kpu4_c3_s1_resume_derived_latch_is_pushed_and_pull_stays_inactive_until_compaction() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, WritebackPullTestSession,
        };
        use crate::session::info::Info;
        use crate::session::persistence::TestGrokHomeGuard;
        use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
            Inactive, Selected,
        };
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
        use xai_grok_test_support::MockInferenceServer;

        let _canary = pull_latch_helpers::RealHomeCanary::arm();
        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(move || {
                pull_latch_helpers::guarded_current_thread_local(async move {
                    let info = Info {
                        id: agent_client_protocol::SessionId::new("kpu4-c3-s1"),
                        cwd: "/tmp".into(),
                    };
                    let mock_backend = MockBackendServer::start().await;
                    let _backend_guard =
                        crate::remote::client::TestBackendBaseUrlGuard::set(mock_backend.url());
                    let parent_home = tempfile::tempdir().unwrap();
                    let pull_home = tempfile::tempdir().unwrap();

                    let (disk_latch_before_resume, resumed_live_latch) = {
                        let _home_guard = TestGrokHomeGuard::set(parent_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");

                        // A pre-port session: Discovery in its history and no stored latch.
                        let storage =
                            JsonlStorageAdapter::with_root(parent_home.path().to_path_buf());
                        storage
                            .init_session(&info, agent_client_protocol::ModelId::new("test"))
                            .await
                            .unwrap();
                        let discovery = |raw: serde_json::Value| ConversationItem::Discovery {
                            item: ToolSearchItem::from_wire(raw)
                                .expect("fixture is a tool_search item"),
                        };
                        for item in [
                            ConversationItem::system("s1 system prompt"),
                            ConversationItem::user("s1 prior user"),
                            discovery(serde_json::json!({
                                "type": "tool_search_call",
                                "id": "tsc_s1",
                                "call_id": "call_S1",
                                "status": "completed",
                                "execution": "client",
                                "arguments": { "query": "crm order management", "limit": 8 }
                            })),
                            discovery(serde_json::json!({
                                "type": "tool_search_output",
                                "id": "tso_s1",
                                "call_id": "call_S1",
                                "status": "completed",
                                "execution": "client",
                                "tools": [{
                                    "type": "namespace",
                                    "name": "mcp__ratchet_fixture",
                                    "tools": [{ "type": "function", "name": "crm_fixture_tool_00" }]
                                }]
                            })),
                            ConversationItem::assistant("s1 prior assistant"),
                        ] {
                            storage.append_chat_message(&info, &item).await.unwrap();
                        }
                        let summary_path =
                            crate::session::persistence::session_dir(&info).join("summary.json");
                        let mut summary: serde_json::Value = serde_json::from_slice(
                            &std::fs::read(&summary_path).expect("seeded summary"),
                        )
                        .unwrap();
                        summary
                            .as_object_mut()
                            .expect("summary object")
                            .remove("native_form_latch");
                        std::fs::write(&summary_path, serde_json::to_vec(&summary).unwrap())
                            .unwrap();
                        let disk_latch_before_resume = storage
                            .load_summary(&info)
                            .await
                            .ok()
                            .and_then(|summary| summary.native_form_latch);

                        let (session, _) = WritebackPullTestSession::open_existing(
                            &server,
                            auth_manager,
                            info.clone(),
                            None,
                            false,
                        )
                        .await;
                        let resumed_live_latch = *session.actor().native_form_latch.lock();
                        session.queue_acp_update("s1 resumed");
                        session.flush_persistence().await;
                        mock_backend.wait_for_upserts(&info.id.0, 1).await;
                        session.shutdown_in(parent_home.path()).await;
                        (disk_latch_before_resume, resumed_live_latch)
                    };

                    let stored_latch = mock_backend.stored_latch(&info.id.0);

                    let (hydrated_latch, pulled_req, post_compact_req) = {
                        let _home_guard = TestGrokHomeGuard::set(pull_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        let (resumed, hydrated_summary) =
                            WritebackPullTestSession::pull_and_resume(
                                &server,
                                auth_manager,
                                info,
                                mock_backend.url(),
                            )
                            .await;
                        let hydrated_latch = hydrated_summary.native_form_latch;

                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("s1 pulled turn"),
                        );
                        pull_latch_helpers::reset_selection_counts();
                        let pulled_turn = pull_latch_helpers::run_prompt(
                            resumed.actor(),
                            "kpu4 s1 pulled",
                            "kpu4-c3-s1-pulled",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&pulled_turn, "s1 pulled sends");
                        let pulled_req = pull_latch_helpers::last_primary_requirement();

                        pull_latch_helpers::run_compact_ok(resumed.actor(), &server).await;
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("s1 post compact"),
                        );
                        pull_latch_helpers::reset_selection_counts();
                        let post_compact = pull_latch_helpers::run_prompt(
                            resumed.actor(),
                            "kpu4 s1 post compact",
                            "kpu4-c3-s1-post",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&post_compact, "s1 post compact sends");
                        let post_compact_req = pull_latch_helpers::last_primary_requirement();
                        resumed.shutdown_in(pull_home.path()).await;
                        (hydrated_latch, pulled_req, post_compact_req)
                    };

                    println!(
                        "KPU4_C3_S1_DIAG disk_latch_before_resume={disk_latch_before_resume:?} resumed_live_latch={resumed_live_latch:?} stored_latch={stored_latch:?} hydrated_latch={hydrated_latch:?} pulled_req={pulled_req:?} post_compact_req={post_compact_req:?}"
                    );

                    assert_eq!(
                        disk_latch_before_resume, None,
                        "precondition: a pre-port session stores no latch"
                    );
                    assert!(
                        resumed_live_latch.d2_sent_since_cut,
                        "precondition: resume derives the latch from the Discovery rows"
                    );
                    assert_eq!(
                        stored_latch
                            .as_ref()
                            .and_then(|v| v.get("d2_sent_since_cut"))
                            .and_then(|v| v.as_bool()),
                        Some(true),
                        "the latch derived at resume must be pushed, got {stored_latch:?} (pulled_req={pulled_req:?})"
                    );
                    assert_eq!(
                        pulled_req,
                        Some(Inactive),
                        "a fresh-dir pull of a resume-derived latched session must settle Inactive \
                         (hydrated_latch={hydrated_latch:?})"
                    );
                    assert_eq!(
                        post_compact_req,
                        Some(Selected),
                        "compaction clears the latch, so the next turn re-enters Selected"
                    );
                });
            });
        });
    }

    #[test]
    #[should_panic(expected = "multi_thread runtime")]
    fn kpu4_c3_n7_seam_guard_refuses_multi_thread_runtime() {
        let home = tempfile::tempdir().unwrap();
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let _guard = crate::session::persistence::TestGrokHomeGuard::set(home.path());
            });
    }

    #[test]
    fn kpu4_c3_n7_seam_read_off_the_guard_thread_panics() {
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        pull_latch_helpers::guarded_current_thread_local(async move {
            let _guard = crate::session::persistence::TestGrokHomeGuard::set(&home_path);
            assert_eq!(
                crate::session::persistence::effective_grok_home(),
                home_path
            );
            let off_thread =
                tokio::task::spawn_blocking(crate::session::persistence::effective_grok_home).await;
            assert!(
                off_thread.as_ref().is_err_and(|e| e.is_panic()),
                "a grok home read from the guarded runtime's blocking pool must panic, got {off_thread:?}"
            );
            let off_thread_url =
                tokio::task::spawn_blocking(crate::remote::client::test_backend_base_url_override)
                    .await;
            assert!(
                off_thread_url.as_ref().is_err_and(|e| e.is_panic()),
                "a backend base-url read from the guarded runtime's blocking pool must panic"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn kpu4_c3_c_writeback_compact_clears_pushed_latch_reenters_selected() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, WritebackPullTestSession,
        };
        use crate::session::info::Info;
        use crate::session::persistence::{NativeFormLatch, TestGrokHomeGuard};
        use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected;
        use xai_grok_test_support::MockInferenceServer;

        let _canary = pull_latch_helpers::RealHomeCanary::arm();
        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(move || {
                pull_latch_helpers::guarded_current_thread_local(async move {
                    let info = Info {
                        id: agent_client_protocol::SessionId::new("kpu4-c3-c"),
                        cwd: "/tmp".into(),
                    };
                    let mock_backend = MockBackendServer::start().await;
                    let _backend_guard =
                        crate::remote::client::TestBackendBaseUrlGuard::set(mock_backend.url());
                    let parent_home = tempfile::tempdir().unwrap();
                    let pull_home = tempfile::tempdir().unwrap();

                    let live_latch = {
                        let _home_guard = TestGrokHomeGuard::set(parent_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");

                        let storage =
                            JsonlStorageAdapter::with_root(parent_home.path().to_path_buf());
                        storage
                            .init_session(&info, agent_client_protocol::ModelId::new("test"))
                            .await
                            .unwrap();
                        storage
                            .update_native_form_latch(
                                &info,
                                NativeFormLatch {
                                    d2_sent_since_cut: true,
                                    thinking_cut_after_item: None,
                                },
                            )
                            .await
                            .unwrap();
                        for item in [
                            ConversationItem::system("c3c system prompt"),
                            ConversationItem::user("c3c prior user"),
                            ConversationItem::assistant("c3c prior assistant"),
                        ] {
                            storage.append_chat_message(&info, &item).await.unwrap();
                        }

                        let (session, initial_summary) =
                            WritebackPullTestSession::open_existing(
                                &server,
                                auth_manager,
                                info.clone(),
                                None,
                                false,
                            )
                            .await;
                        assert_eq!(
                            initial_summary.native_form_latch,
                            Some(NativeFormLatch {
                                d2_sent_since_cut: true,
                                thinking_cut_after_item: None,
                            })
                        );

                        session.queue_acp_update("c3c initial latched");
                        session.flush_persistence().await;
                        mock_backend.wait_for_upserts(&info.id.0, 1).await;

                        pull_latch_helpers::run_compact_ok(session.actor(), &server).await;
                        assert!(
                            !session.actor().native_form_latch.lock().d2_sent_since_cut,
                            "compaction must clear live d2_sent_since_cut"
                        );

                        let live_latch = *session.actor().native_form_latch.lock();
                        session.queue_acp_update("c3c post compact");
                        session.flush_persistence().await;
                        mock_backend.wait_for_upserts(&info.id.0, 2).await;
                        session.shutdown_in(parent_home.path()).await;
                        live_latch
                    };

                    let pushed_after_compact = mock_backend.last_save_latch(&info.id.0);
                    let stored_after_compact = mock_backend.stored_latch(&info.id.0);

                    let (hydrated_latch, pulled_req) = {
                        let _home_guard = TestGrokHomeGuard::set(pull_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        let (resumed, hydrated_summary) =
                            WritebackPullTestSession::pull_and_resume(
                                &server,
                                auth_manager,
                                info,
                                mock_backend.url(),
                            )
                            .await;
                        let hydrated_latch = hydrated_summary.native_form_latch;

                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3c pulled after compact"),
                        );
                        pull_latch_helpers::reset_selection_counts();
                        let pulled_turn = pull_latch_helpers::run_prompt(
                            resumed.actor(),
                            "kpu4 c3c pulled",
                            "kpu4-c3-c-pulled",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&pulled_turn, "c3c pulled sends");
                        let pulled_req = pull_latch_helpers::last_primary_requirement();
                        resumed.shutdown_in(pull_home.path()).await;
                        (hydrated_latch, pulled_req)
                    };

                    println!(
                        "KPU4_C3_C_DIAG live_latch={live_latch:?} pushed_after_compact={pushed_after_compact:?} stored_after_compact={stored_after_compact:?} hydrated_latch={hydrated_latch:?} pulled_req={pulled_req:?}"
                    );

                    assert_eq!(
                        pushed_after_compact
                            .as_ref()
                            .and_then(|v| v.get("d2_sent_since_cut"))
                            .and_then(|v| v.as_bool()),
                        Some(false),
                        "post-compaction flush must push cleared d2_sent_since_cut=false, got {pushed_after_compact:?} (pulled_req={pulled_req:?})"
                    );
                    assert_eq!(
                        stored_after_compact
                            .as_ref()
                            .and_then(|v| v.get("d2_sent_since_cut"))
                            .and_then(|v| v.as_bool()),
                        Some(false),
                        "stored backend metadata must carry cleared d2_sent_since_cut=false, got {stored_after_compact:?}"
                    );
                    assert_eq!(
                        pulled_req,
                        Some(Selected),
                        "pulled session after compaction must re-enter Selected"
                    );
                });
            });
        });
    }

    #[test]
    #[serial_test::serial]
    fn kpu4_c3_d_fork_child_pulled_stays_inactive() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, WritebackPullTestSession,
        };
        use crate::session::fork::{ForkSessionRequest, fork_session};
        use crate::session::info::Info;
        use crate::session::persistence::TestGrokHomeGuard;
        use xai_grok_sampling_types::ApiBackend;
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
            Inactive, Selected,
        };
        use xai_grok_test_support::MockInferenceServer;

        let _canary = pull_latch_helpers::RealHomeCanary::arm();
        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(move || {
                pull_latch_helpers::guarded_current_thread_local(async move {
                    let mock_backend = MockBackendServer::start().await;
                    let _backend_guard =
                        crate::remote::client::TestBackendBaseUrlGuard::set(mock_backend.url());
                    let mut pulled_results = Vec::new();

                    for variant in ["b_style_no_switch", "a_style_switch_drop"] {
                        let switch_drop = variant == "a_style_switch_drop";
                        let parent_id = format!("kpu4-c3-d-parent-{variant}");
                        let child_id = format!("kpu4-c3-d-child-{variant}");
                        let parent_home = tempfile::tempdir().unwrap();
                        let pull_home = tempfile::tempdir().unwrap();

                        let (local_child_latch, local_child_settle) = {
                            let _home_guard = TestGrokHomeGuard::set(parent_home.path());
                            let auth_dir = tempfile::tempdir().unwrap();
                            let auth_manager =
                                pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                            let server = MockInferenceServer::start().await.expect("mock server");
                            server.enqueue_response(
                                "/v1/messages",
                                pull_latch_helpers::messages_discovery_pair_sse("c3d seed search"),
                            );
                            server.enqueue_response(
                                "/v1/messages",
                                pull_latch_helpers::messages_stop_sse("c3d inactive d2"),
                            );

                            let parent_info = Info {
                                id: agent_client_protocol::SessionId::new(parent_id.clone()),
                                cwd: "/tmp".into(),
                            };
                            let parent = WritebackPullTestSession::open_new(
                                &server,
                                auth_manager.clone(),
                                parent_info.clone(),
                            )
                            .await;
                            parent
                                .actor()
                                .chat_state_handle
                                .push_user_message_and_ack(ConversationItem::system(
                                    "c3d system prompt",
                                ))
                                .await;

                            pull_latch_helpers::reset_selection_counts();
                            let t1 = pull_latch_helpers::run_prompt(
                                parent.actor(),
                                "kpu4 c3d seed",
                                "kpu4-c3d-seed",
                            )
                            .await;
                            pull_latch_helpers::assert_turn_ok(&t1, "c3d seed sends");
                            assert_eq!(
                                pull_latch_helpers::last_primary_requirement(),
                                Some(Selected)
                            );

                            pull_latch_helpers::set_bridge_only(parent.actor()).await;
                            pull_latch_helpers::reset_selection_counts();
                            let t2 = pull_latch_helpers::run_prompt(
                                parent.actor(),
                                "kpu4 c3d inactive",
                                "kpu4-c3d-inactive",
                            )
                            .await;
                            pull_latch_helpers::assert_turn_ok(&t2, "c3d inactive sends");
                            assert_eq!(
                                pull_latch_helpers::last_primary_requirement(),
                                Some(Inactive)
                            );
                            assert!(parent.actor().native_form_latch.lock().d2_sent_since_cut);

                            if switch_drop {
                                pull_latch_helpers::restore_searchable_tools(parent.actor()).await;
                                pull_latch_helpers::switch_to_backend(
                                    parent.actor(),
                                    "gpt-5.4",
                                    ApiBackend::Responses,
                                    false,
                                    &server.url(),
                                )
                                .await;
                                pull_latch_helpers::switch_to_backend(
                                    parent.actor(),
                                    "test",
                                    ApiBackend::Messages,
                                    true,
                                    &server.url(),
                                )
                                .await;
                                parent.queue_acp_update("c3d post-switch flush");
                            }

                            parent.flush_persistence().await;
                            mock_backend.wait_for_upserts(&parent_id, 1).await;
                            parent.shutdown_in(parent_home.path()).await;

                            let fork_resp = fork_session(
                                ForkSessionRequest {
                                    source_session_id: parent_id.clone(),
                                    source_cwd: parent_info.cwd.clone(),
                                    new_cwd: parent_info.cwd.clone(),
                                    new_session_id: Some(child_id.clone()),
                                    ..Default::default()
                                },
                                "ag1.000001",
                                Some(auth_manager.clone()),
                            )
                            .await
                            .expect("fork_session");
                            mock_backend
                                .wait_for_upserts(&fork_resp.new_session_id, 1)
                                .await;

                            let child_info = Info {
                                id: agent_client_protocol::SessionId::new(fork_resp.new_session_id),
                                cwd: parent_info.cwd,
                            };
                            server.enqueue_response(
                                "/v1/messages",
                                pull_latch_helpers::messages_stop_sse("c3d local child"),
                            );
                            let (local_child, local_summary) =
                                WritebackPullTestSession::open_existing(
                                    &server,
                                    auth_manager,
                                    child_info,
                                    None,
                                    false,
                                )
                                .await;
                            assert_eq!(
                                local_summary
                                    .native_form_latch
                                    .as_ref()
                                    .map(|l| l.d2_sent_since_cut),
                                Some(true),
                                "local fork child ({variant}) summary must carry d2_sent_since_cut=true"
                            );
                            pull_latch_helpers::reset_selection_counts();
                            let local_turn = pull_latch_helpers::run_prompt(
                                local_child.actor(),
                                "kpu4 c3d local child",
                                "kpu4-c3d-local",
                            )
                            .await;
                            pull_latch_helpers::assert_turn_ok(
                                &local_turn,
                                "c3d local child sends",
                            );
                            let local_child_settle =
                                pull_latch_helpers::last_primary_requirement();
                            local_child.shutdown_in(parent_home.path()).await;
                            (local_summary.native_form_latch, local_child_settle)
                        };

                        let parent_pushed_latch = mock_backend.last_save_latch(&parent_id);
                        let child_pushed_latch = mock_backend.last_upsert_latch(&child_id);

                        let (pulled_child_latch, pulled_child_settle) = {
                            let _home_guard = TestGrokHomeGuard::set(pull_home.path());
                            let auth_dir = tempfile::tempdir().unwrap();
                            let auth_manager =
                                pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                            let server = MockInferenceServer::start().await.expect("mock server");
                            let child_info = Info {
                                id: agent_client_protocol::SessionId::new(child_id.clone()),
                                cwd: "/tmp".into(),
                            };
                            server.enqueue_response(
                                "/v1/messages",
                                pull_latch_helpers::messages_stop_sse("c3d pulled child"),
                            );
                            let (pulled_child, pulled_summary) =
                                WritebackPullTestSession::pull_and_resume(
                                    &server,
                                    auth_manager,
                                    child_info,
                                    mock_backend.url(),
                                )
                                .await;
                            pull_latch_helpers::reset_selection_counts();
                            let pulled_turn = pull_latch_helpers::run_prompt(
                                pulled_child.actor(),
                                "kpu4 c3d pulled child",
                                "kpu4-c3d-pulled",
                            )
                            .await;
                            pull_latch_helpers::assert_turn_ok(
                                &pulled_turn,
                                "c3d pulled child sends",
                            );
                            let pulled_child_settle =
                                pull_latch_helpers::last_primary_requirement();
                            pulled_child.shutdown_in(pull_home.path()).await;
                            (pulled_summary.native_form_latch, pulled_child_settle)
                        };

                        println!(
                            "KPU4_C3_D_MEASURE variant={variant} parent_pushed_latch={parent_pushed_latch:?} child_pushed_latch={child_pushed_latch:?} local_child_latch={local_child_latch:?} local_child_settle={local_child_settle:?} pulled_child_latch={pulled_child_latch:?} pulled_child_settle={pulled_child_settle:?}"
                        );
                        assert_eq!(
                            local_child_settle,
                            Some(Inactive),
                            "local fork child ({variant}) must settle Inactive"
                        );
                        pulled_results.push((variant, child_pushed_latch, pulled_child_settle));
                    }

                    for (variant, child_pushed_latch, pulled_child_settle) in pulled_results {
                        assert_eq!(
                            child_pushed_latch
                                .as_ref()
                                .and_then(|v| v.get("d2_sent_since_cut"))
                                .and_then(|v| v.as_bool()),
                            Some(true),
                            "fork child ({variant}) upsert metadata must carry d2_sent_since_cut=true, got {child_pushed_latch:?}"
                        );
                        assert_eq!(
                            pulled_child_settle,
                            Some(Inactive),
                            "pulled fork child ({variant}) must match local fork child Inactive (RED: fork.rs:191 hardcodes native_form_latch: None)"
                        );
                    }
                });
            });
        });
    }

    #[test]
    #[serial_test::serial]
    fn kpu4_c3_d_fork_child_pull_stays_inactive_until_compaction() {
        use crate::sampling::ConversationItem;
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers::{
            self, WritebackPullTestSession,
        };
        use crate::session::fork::{ForkSessionRequest, fork_session};
        use crate::session::info::Info;
        use crate::session::persistence::TestGrokHomeGuard;
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::{
            Inactive, Selected,
        };
        use xai_grok_test_support::MockInferenceServer;

        let _canary = pull_latch_helpers::RealHomeCanary::arm();
        pull_latch_helpers::with_row_selector_opt_in(|| {
            pull_latch_helpers::block_on_session(move || {
                pull_latch_helpers::guarded_current_thread_local(async move {
                    let mock_backend = MockBackendServer::start().await;
                    let _backend_guard =
                        crate::remote::client::TestBackendBaseUrlGuard::set(mock_backend.url());
                    let parent_home = tempfile::tempdir().unwrap();
                    let pull_home = tempfile::tempdir().unwrap();
                    let parent_id = "kpu4-c3-d-compact-parent";
                    let child_id = "kpu4-c3-d-compact-child";

                    {
                        let _home_guard = TestGrokHomeGuard::set(parent_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_discovery_pair_sse(
                                "c3d compact seed search",
                            ),
                        );
                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3d compact inactive d2"),
                        );

                        let parent_info = Info {
                            id: agent_client_protocol::SessionId::new(parent_id),
                            cwd: "/tmp".into(),
                        };
                        let parent = WritebackPullTestSession::open_new(
                            &server,
                            auth_manager.clone(),
                            parent_info.clone(),
                        )
                        .await;
                        parent
                            .actor()
                            .chat_state_handle
                            .push_user_message_and_ack(ConversationItem::system(
                                "c3d compact system prompt",
                            ))
                            .await;

                        pull_latch_helpers::reset_selection_counts();
                        let t1 = pull_latch_helpers::run_prompt(
                            parent.actor(),
                            "kpu4 c3d compact seed",
                            "kpu4-c3d-compact-seed",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t1, "c3d compact seed sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Selected)
                        );

                        pull_latch_helpers::set_bridge_only(parent.actor()).await;
                        pull_latch_helpers::reset_selection_counts();
                        let t2 = pull_latch_helpers::run_prompt(
                            parent.actor(),
                            "kpu4 c3d compact inactive",
                            "kpu4-c3d-compact-inactive",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(&t2, "c3d compact inactive sends");
                        assert_eq!(
                            pull_latch_helpers::last_primary_requirement(),
                            Some(Inactive)
                        );
                        assert!(parent.actor().native_form_latch.lock().d2_sent_since_cut);

                        parent.flush_persistence().await;
                        mock_backend.wait_for_upserts(parent_id, 1).await;
                        parent.shutdown_in(parent_home.path()).await;

                        let fork_resp = fork_session(
                            ForkSessionRequest {
                                source_session_id: parent_id.to_string(),
                                source_cwd: parent_info.cwd.clone(),
                                new_cwd: parent_info.cwd,
                                new_session_id: Some(child_id.to_string()),
                                ..Default::default()
                            },
                            "ag1.000001",
                            Some(auth_manager),
                        )
                        .await
                        .expect("fork_session");
                        mock_backend
                            .wait_for_upserts(&fork_resp.new_session_id, 1)
                            .await;
                    }

                    let child_pushed_latch = mock_backend.last_upsert_latch(child_id);

                    let (pulled_child_latch, pulled_req, post_compact_req) = {
                        let _home_guard = TestGrokHomeGuard::set(pull_home.path());
                        let auth_dir = tempfile::tempdir().unwrap();
                        let auth_manager =
                            pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
                        let server = MockInferenceServer::start().await.expect("mock server");
                        let child_info = Info {
                            id: agent_client_protocol::SessionId::new(child_id),
                            cwd: "/tmp".into(),
                        };

                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3d compact pulled child"),
                        );
                        let (pulled_child, pulled_summary) =
                            WritebackPullTestSession::pull_and_resume(
                                &server,
                                auth_manager,
                                child_info,
                                mock_backend.url(),
                            )
                            .await;
                        let pulled_child_latch = pulled_summary.native_form_latch;

                        pull_latch_helpers::reset_selection_counts();
                        let pulled_turn = pull_latch_helpers::run_prompt(
                            pulled_child.actor(),
                            "kpu4 c3d compact pulled",
                            "kpu4-c3d-compact-pulled",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(
                            &pulled_turn,
                            "c3d compact pulled child sends",
                        );
                        let pulled_req = pull_latch_helpers::last_primary_requirement();

                        pull_latch_helpers::run_compact_ok(pulled_child.actor(), &server).await;
                        assert!(
                            !pulled_child.actor().native_form_latch.lock().d2_sent_since_cut,
                            "compaction on pulled fork child must clear live d2_sent_since_cut"
                        );

                        server.enqueue_response(
                            "/v1/messages",
                            pull_latch_helpers::messages_stop_sse("c3d compact post compact"),
                        );
                        pull_latch_helpers::reset_selection_counts();
                        let post_compact = pull_latch_helpers::run_prompt(
                            pulled_child.actor(),
                            "kpu4 c3d compact post compact",
                            "kpu4-c3d-compact-post",
                        )
                        .await;
                        pull_latch_helpers::assert_turn_ok(
                            &post_compact,
                            "c3d compact post compact sends",
                        );
                        let post_compact_req = pull_latch_helpers::last_primary_requirement();
                        pulled_child.shutdown_in(pull_home.path()).await;
                        (pulled_child_latch, pulled_req, post_compact_req)
                    };

                    println!(
                        "KPU4_C3_D_COMPACT_DIAG child_pushed_latch={child_pushed_latch:?} pulled_child_latch={pulled_child_latch:?} pulled_req={pulled_req:?} post_compact_req={post_compact_req:?}"
                    );

                    assert_eq!(
                        child_pushed_latch
                            .as_ref()
                            .and_then(|v| v.get("d2_sent_since_cut"))
                            .and_then(|v| v.as_bool()),
                        Some(true),
                        "fork child upsert metadata must carry d2_sent_since_cut=true, got {child_pushed_latch:?} (pulled_req={pulled_req:?})"
                    );
                    assert_eq!(
                        pulled_req,
                        Some(Inactive),
                        "pulled fork child must stay Inactive before compaction"
                    );
                    assert_eq!(
                        post_compact_req,
                        Some(Selected),
                        "pulled fork child must re-enter Selected after compaction"
                    );
                });
            });
        });
    }

    /// Harness pin for the latch replace-safety tests: seeded metadata is served back, a held upsert is not
    /// applied until release, and on release it replaces the stored metadata (the live backend's semantics).
    #[tokio::test]
    async fn latch_safety_harness_mock_hold_release_and_seed() {
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
        use crate::session::export::ExportedMetadata;

        let mock = MockBackendServer::start().await;
        let _backend_guard = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
        let auth_dir = tempfile::tempdir().unwrap();
        let client = crate::remote::BackendClient::with_base_url(mock.url())
            .with_auth_manager(pull_latch_helpers::writeback_test_auth_manager(auth_dir.path()));
        let id = "latch-safety-harness-mock";
        let seeded = serde_json::json!({ "d2_sent_since_cut": true, "thinking_cut_after_item": 7 });
        mock.seed(
            id,
            serde_json::json!({ "cwd": "/tmp", "nativeFormLatch": seeded.clone() }),
        );
        let loaded = client.load_session_data(id).await.expect("seeded session loads");
        assert_eq!(
            loaded
                .session
                .and_then(|s| s.metadata)
                .and_then(|m| m.get("nativeFormLatch").cloned()),
            Some(seeded.clone())
        );

        let replacement: ExportedMetadata = serde_json::from_value(serde_json::json!({
            "cwd": "/tmp",
            "nativeFormLatch": { "d2_sent_since_cut": false },
        }))
        .unwrap();
        mock.hold(MockRoute::Upsert, id);
        let held_put = client.upsert_session(id, &replacement, "ag1.000001");
        let observe = async {
            assert!(
                mock.wait_until(std::time::Duration::from_secs(5), |m| {
                    m.hold_arrivals(MockRoute::Upsert, id) == 1
                })
                .await,
                "held upsert must reach the mock"
            );
            assert_eq!(mock.upsert_count(id), 0, "a held upsert is not recorded yet");
            assert_eq!(mock.stored_latch(id), Some(seeded.clone()));
            mock.release(MockRoute::Upsert, id);
        };
        let (put, ()) = tokio::join!(held_put, observe);
        put.expect("released upsert succeeds");
        assert_eq!(mock.upsert_count(id), 1);
        assert_eq!(mock.save_count(id), 0);
        assert_eq!(
            mock.stored_latch(id),
            Some(serde_json::json!({ "d2_sent_since_cut": false })),
            "the released upsert replaces the stored latch"
        );
    }

    /// Seeds a fork source under the current GROK_HOME, forks it while the child's registration PUT is held at
    /// the mock, and returns the child's RemoteSync built the way `init_remote_sync` builds it: from the child's
    /// disk summary (`ExportedMetadata::from_summary`).
    async fn latch_safety_fork_with_held_put(
        mock: &MockBackendServer,
        auth_manager: std::sync::Arc<xai_grok_login::AuthManager>,
        parent_id: &str,
        child_id: &str,
        source_latch: Option<crate::session::persistence::NativeFormLatch>,
    ) -> crate::remote::sync::RemoteSync {
        use crate::session::export::ExportedMetadata;
        use crate::session::fork::{ForkSessionRequest, fork_session};
        use crate::session::info::Info;
        use crate::session::persistence::default_model_id;
        use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};

        let storage =
            JsonlStorageAdapter::with_root(crate::session::persistence::effective_grok_home());
        let source = Info {
            id: agent_client_protocol::SessionId::new(parent_id),
            cwd: "/tmp".into(),
        };
        let mut summary = storage.init_session(&source, default_model_id()).await.unwrap();
        summary.native_form_latch = source_latch;
        storage.write_summary_sync(&source, &summary).unwrap();

        mock.hold(MockRoute::Upsert, child_id);
        fork_session(
            ForkSessionRequest {
                source_session_id: parent_id.to_owned(),
                source_cwd: "/tmp".into(),
                new_cwd: "/tmp".into(),
                new_session_id: Some(child_id.to_owned()),
                ..Default::default()
            },
            "ag1.000001",
            Some(auth_manager.clone()),
        )
        .await
        .expect("fork_session");
        assert!(
            mock.wait_until(std::time::Duration::from_secs(5), |m| {
                m.hold_arrivals(MockRoute::Upsert, child_id) == 1
            })
            .await,
            "the fork registration PUT must reach the mock and park"
        );

        let child = Info {
            id: agent_client_protocol::SessionId::new(child_id),
            cwd: "/tmp".into(),
        };
        let child_summary = storage.load_session(&child).await.unwrap().summary;
        assert_eq!(
            child_summary.native_form_latch, source_latch,
            "the child's disk latch is the copy-time latch"
        );
        let client = crate::remote::BackendClient::with_base_url(mock.url())
            .with_auth_manager(auth_manager);
        crate::remote::sync::RemoteSync::new(
            child_id.to_owned(),
            ExportedMetadata::from_summary(&child_summary),
            client,
        )
    }

    fn latch_safety_child_update(child_id: &str) -> agent_client_protocol::SessionNotification {
        agent_client_protocol::SessionNotification::new(
            agent_client_protocol::SessionId::new(child_id),
            agent_client_protocol::SessionUpdate::UserMessageChunk(
                agent_client_protocol::ContentChunk::new(agent_client_protocol::ContentBlock::Text(
                    agent_client_protocol::TextContent::new("latch safety child turn"),
                )),
            ),
        )
    }

    /// Shared body for F1/F2: the child authors `live` and flushes while the fork PUT (carrying the copy-time
    /// `source_latch`) is parked; the PUT is then released. The live session is the latch owner, so the stored
    /// latch must end as `live`.
    async fn latch_safety_fork_put_vs_child_first_post(
        tag: &str,
        source_latch: Option<crate::session::persistence::NativeFormLatch>,
        live: crate::session::persistence::NativeFormLatch,
    ) {
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
        use crate::session::persistence::TestGrokHomeGuard;

        let home = tempfile::tempdir().unwrap();
        let _home_guard = TestGrokHomeGuard::set(home.path());
        let mock = MockBackendServer::start().await;
        let _backend_guard = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
        let auth_dir = tempfile::tempdir().unwrap();
        let auth_manager = pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
        let parent_id = format!("latch-safety-{tag}-parent");
        let child_id = format!("latch-safety-{tag}-child");

        let sync = latch_safety_fork_with_held_put(
            &mock,
            auth_manager,
            &parent_id,
            &child_id,
            source_latch,
        )
        .await;
        sync.set_native_form_latch(live);
        sync.queue(latch_safety_child_update(&child_id));
        sync.flush();

        // Give an unordered child its chance to post while the fork PUT is still parked.
        let child_posted_early = mock
            .wait_until(std::time::Duration::from_millis(500), |m| {
                m.upsert_count(&child_id) >= 1
            })
            .await;
        mock.release(MockRoute::Upsert, &child_id);
        assert!(
            mock.wait_until(std::time::Duration::from_secs(5), |m| {
                m.upsert_count(&child_id) >= 2 && m.save_count(&child_id) >= 1
            })
            .await,
            "both the fork PUT and the child's upsert must land"
        );
        let stored = mock.stored_latch(&child_id);
        println!(
            "LATCH_SAFETY_{tag} child_posted_while_put_parked={child_posted_early} upserts={} saves={} stored={stored:?}",
            mock.upsert_count(&child_id),
            mock.save_count(&child_id)
        );
        assert_eq!(
            stored,
            Some(serde_json::to_value(live).unwrap()),
            "{tag}: the fork registration PUT (copy-time latch {source_latch:?}) must not replace the child's live latch"
        );
        drop(sync);
    }

    /// F1: pre-port source (no latch). The child derives Some(true) and posts it before the fork PUT lands.
    #[tokio::test]
    #[serial_test::serial]
    async fn latch_safety_f1_fork_put_after_child_post_keeps_live_true() {
        latch_safety_fork_put_vs_child_first_post(
            "F1",
            None,
            crate::session::persistence::NativeFormLatch {
                d2_sent_since_cut: true,
                thinking_cut_after_item: None,
            },
        )
        .await;
    }

    /// F2: the source was latched (copy-time Some(true, cut 5)); the child compacts and authors Some(false)
    /// before the fork PUT lands. The stale PUT must not re-latch it.
    #[tokio::test]
    #[serial_test::serial]
    async fn latch_safety_f2_fork_put_after_child_post_keeps_live_false() {
        latch_safety_fork_put_vs_child_first_post(
            "F2",
            Some(crate::session::persistence::NativeFormLatch {
                d2_sent_since_cut: true,
                thinking_cut_after_item: Some(5),
            }),
            crate::session::persistence::NativeFormLatch {
                d2_sent_since_cut: false,
                thinking_cut_after_item: None,
            },
        )
        .await;
    }

    /// P1: a malformed remote latch must survive a pull (local latch None) and the next flush: the stored value may be
    /// replaced only by a well-formed latch the live session authored. Drives the open-on-miss chain: pull into a
    /// fresh GROK_HOME, the RemoteSync snapshot from the hydrated summary (persistence.rs init), then queue+flush.
    #[tokio::test]
    #[serial_test::serial]
    async fn latch_safety_p1_malformed_remote_latch_survives_pull_and_flush() {
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
        use crate::session::persistence::TestGrokHomeGuard;

        let home = tempfile::tempdir().unwrap();
        let _home_guard = TestGrokHomeGuard::set(home.path());
        let mock = MockBackendServer::start().await;
        let _backend_guard = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
        let auth_dir = tempfile::tempdir().unwrap();
        let auth_manager = pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
        let id = "latch-safety-p1";
        let raw = serde_json::json!({ "d2_sent_since_cut": "yes" });
        mock.seed(
            id,
            serde_json::json!({ "cwd": "/tmp/latch-safety-p1", "nativeFormLatch": raw.clone() }),
        );
        let client = crate::remote::BackendClient::with_base_url(mock.url())
            .with_auth_manager(auth_manager);

        let crate::remote::PullResult::Hydrated(info) = crate::remote::pull_session_to_local(id, &client).await.unwrap() else {
            panic!("seeded session must hydrate");
        };
        let summary: crate::session::persistence::Summary = serde_json::from_slice(
            &std::fs::read(crate::session::persistence::session_dir(&info).join("summary.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(summary.native_form_latch, None, "the local latch stays None (no oracle change)");

        let sync = crate::remote::sync::RemoteSync::new(
            id.to_owned(),
            crate::session::export::ExportedMetadata::from_summary(&summary),
            client,
        );
        sync.queue(latch_safety_child_update(id));
        sync.flush();
        assert!(
            mock.wait_until(std::time::Duration::from_secs(5), |m| {
                m.save_count(id) >= 1 && m.upsert_count(id) >= 1
            })
            .await,
            "the flush lands"
        );
        let (saves, upserts) = mock.metadata_latches_since(id, 0, 0);
        println!("LATCH_SAFETY_P1 saves={saves:?} upserts={upserts:?} stored={:?}", mock.stored_latch(id));
        assert_eq!(mock.stored_latch(id), Some(raw), "the malformed remote latch is echoed back raw");
        drop(sync);
    }

    /// F timeout: the fork PUT is parked past the child's registration wait, so the child posts first; when the
    /// late PUT finally lands, the child's live latch must still be what the backend ends with.
    #[tokio::test]
    #[serial_test::serial]
    async fn latch_safety_f_timeout_late_fork_put_after_wait_expiry_keeps_live_latch() {
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
        use crate::session::persistence::{NativeFormLatch, TestGrokHomeGuard};

        let home = tempfile::tempdir().unwrap();
        let _home_guard = TestGrokHomeGuard::set(home.path());
        let mock = MockBackendServer::start().await;
        let _backend_guard = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
        let auth_dir = tempfile::tempdir().unwrap();
        let auth_manager = pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
        let parent_id = "latch-safety-ft-parent";
        let child_id = "latch-safety-ft-child";
        let live = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: None,
        };

        let sync =
            latch_safety_fork_with_held_put(&mock, auth_manager, parent_id, child_id, None).await;
        sync.set_native_form_latch(live);
        sync.queue(latch_safety_child_update(child_id));
        sync.flush();

        assert!(
            mock.wait_until(std::time::Duration::from_secs(15), |m| {
                m.save_count(child_id) >= 1 && m.upsert_count(child_id) >= 1
            })
            .await,
            "the child must not wait forever on a parked fork PUT"
        );
        assert_eq!(
            mock.hold_arrivals(MockRoute::Upsert, child_id),
            2,
            "the child's upsert arrives while the fork PUT is still parked"
        );
        mock.release(MockRoute::Upsert, child_id);
        assert!(
            mock.wait_until(std::time::Duration::from_secs(5), |m| m.upsert_count(child_id) >= 2)
                .await,
            "the late fork PUT lands"
        );
        let expected = Some(serde_json::to_value(live).unwrap());
        let converged = mock
            .wait_until(std::time::Duration::from_secs(3), |m| {
                m.stored_latch(child_id) == expected
            })
            .await;
        let stored = mock.stored_latch(child_id);
        println!(
            "LATCH_SAFETY_FT upserts={} saves={} stored={stored:?}",
            mock.upsert_count(child_id),
            mock.save_count(child_id)
        );
        assert!(
            converged,
            "a fork PUT that lands after the registration wait expired must not leave the child's live latch replaced (stored {stored:?})"
        );
        drop(sync);
    }

    /// R-lrs-f1: the child's FIFO closes (handle dropped) while the late fork registration PUT is still parked. The
    /// sync task must stay alive until that PUT resolves and then re-upsert its live metadata, otherwise the stale
    /// copy-time PUT (latch None) lands last and drops the live latch.
    #[tokio::test]
    #[serial_test::serial]
    async fn latch_safety_r_lrs_f1_fifo_close_before_late_fork_put_keeps_live_latch() {
        use crate::session::acp_session::native_history_policy_tests::pull_latch_helpers;
        use crate::session::persistence::{NativeFormLatch, TestGrokHomeGuard};

        let home = tempfile::tempdir().unwrap();
        let _home_guard = TestGrokHomeGuard::set(home.path());
        let mock = MockBackendServer::start().await;
        let _backend_guard = crate::remote::client::TestBackendBaseUrlGuard::set(mock.url());
        let auth_dir = tempfile::tempdir().unwrap();
        let auth_manager = pull_latch_helpers::writeback_test_auth_manager(auth_dir.path());
        let parent_id = "latch-safety-lrs-f1-parent";
        let child_id = "latch-safety-lrs-f1-child";
        let live = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: None,
        };

        let sync =
            latch_safety_fork_with_held_put(&mock, auth_manager, parent_id, child_id, None).await;
        sync.set_native_form_latch(live);
        sync.queue(latch_safety_child_update(child_id));
        sync.flush();
        assert!(
            mock.wait_until(std::time::Duration::from_secs(15), |m| {
                m.save_count(child_id) >= 1 && m.upsert_count(child_id) >= 1
            })
            .await,
            "the child's own writes land after the registration wait expires"
        );
        // Close the FIFO while the fork PUT is still parked, and let the task observe it.
        drop(sync);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        mock.release(MockRoute::Upsert, child_id);
        assert!(
            mock.wait_until(std::time::Duration::from_secs(5), |m| m.upsert_count(child_id) >= 2)
                .await,
            "the late fork PUT lands"
        );
        let expected = Some(serde_json::to_value(live).unwrap());
        let converged = mock
            .wait_until(std::time::Duration::from_secs(3), |m| {
                m.stored_latch(child_id) == expected
            })
            .await;
        let stored = mock.stored_latch(child_id);
        println!(
            "LATCH_SAFETY_LRS_F1 upserts={} saves={} stored={stored:?}",
            mock.upsert_count(child_id),
            mock.save_count(child_id)
        );
        assert!(
            converged,
            "a late fork PUT must not be the last writer once the child's FIFO closed (stored {stored:?})"
        );
    }
}
