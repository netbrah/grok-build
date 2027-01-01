//! Forks a saved session to a new working directory with a new session ID.
//! This creates new session files but does not start the session.

use crate::remote::BackendClient;
const FORK_LOG: &str = "xai_fork";
use crate::session::export::ExportedMetadata;
use crate::session::info::Info;
use crate::session::storage::{CopySessionOptions, JsonlStorageAdapter};
#[cfg(not(test))]
use crate::util::grok_home::grok_home;
use agent_client_protocol as acp;
use std::io;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkSessionRequest {
    pub source_session_id: String,
    pub source_cwd: String,
    pub new_cwd: String,
    /// If None, a new ID will be auto-generated.
    #[serde(default)]
    pub new_session_id: Option<String>,
    /// If None, the source session's model will be used.
    #[serde(default)]
    pub new_model_id: Option<String>,
    #[serde(default)]
    pub target_prompt_index: Option<usize>,
    /// Override `session_kind` in the forked summary. Defaults to `"fork"`.
    /// Worktree forks set this to `"worktree"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_kind: Option<String>,
    /// The original workspace directory this worktree session was spawned from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace_dir: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkSessionResponse {
    pub new_session_id: String,
    pub chat_messages_copied: usize,
    pub updates_copied: usize,
    pub plan_state_copied: bool,
    pub new_cwd: String,
    pub parent_session_id: String,
    /// The model ID of the forked session (may differ from source if overridden)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_model_id: Option<String>,
}

/// Uses a plain UUIDv7 with no prefix or source embedding, so IDs stay a constant 36 chars no matter how many fork rounds occur.
fn generate_fork_session_id(_source_id: &str) -> String {
    uuid::Uuid::now_v7().to_string()
}

pub async fn fork_session(
    request: ForkSessionRequest,
    agent_id: &str,
    auth_manager: Option<std::sync::Arc<xai_grok_login::AuthManager>>,
) -> io::Result<ForkSessionResponse> {
    let t0 = std::time::Instant::now();

    #[cfg(test)]
    let root_dir = crate::session::persistence::effective_grok_home();
    #[cfg(not(test))]
    let root_dir = grok_home();
    let storage = JsonlStorageAdapter::with_root(root_dir.clone());

    // Build source and target Info
    let source_info = Info {
        id: acp::SessionId::new(request.source_session_id.clone()),
        cwd: request.source_cwd.clone(),
    };

    let new_session_id = request
        .new_session_id
        .clone()
        .unwrap_or_else(|| generate_fork_session_id(&request.source_session_id));

    let target_info = Info {
        id: acp::SessionId::new(new_session_id.clone()),
        cwd: request.new_cwd.clone(),
    };

    // Copy session data with parent tracking.
    // Runs on the blocking thread pool so concurrent fork copies can execute truly in parallel
    // On a LocalSet, async copy_session_data serializes because the sync disk I/O blocks the single-threaded runtime
    let options = CopySessionOptions {
        mint_session_identity: true,
        parent_session_id: Some(request.source_session_id.clone()),
        new_model_id: request.new_model_id.clone(),
        target_prompt_index: request.target_prompt_index,
        session_kind: request.session_kind.clone(),
        source_workspace_dir: request.source_workspace_dir.clone(),
        prompt_display_cwd: request
            .source_workspace_dir
            .clone()
            .filter(|display| display != &request.new_cwd),
        skip_cwd_transform: request.session_kind.as_deref() == Some("worktree"),
        // Carry the parent's compaction segment archive into the fork so the child retains pre-compaction history
        // The live summary is already copied via chat_history.jsonl
        copy_compaction_segments: true,
        ..Default::default()
    };

    use crate::session::storage::StorageAdapter as _;
    let source_model_id = storage
        .load_summary(&source_info)
        .await
        .ok()
        .map(|summary| summary.current_model_id.0.to_string());

    let result = tokio::task::spawn_blocking(move || {
        storage.copy_session_data_sync(&source_info, &target_info, options)
    })
    .await
    .map_err(|e| io::Error::other(format!("spawn_blocking panicked: {e}")))??;

    // C9 bypass fix: when `x.ai/session/fork` overrides `new_model_id` to a different
    // model row, arm the existing `pending_switch_projection` marker in the forked
    // session directory so session load projects history for the new row without
    // changing `copy.rs` storage format.
    if let Some(target_model) = request.new_model_id.as_deref()
        && source_model_id.as_deref() != Some(target_model)
    {
        let marker_dir = crate::session::persistence::session_dir(&Info {
            id: acp::SessionId::new(new_session_id.clone()),
            cwd: request.new_cwd.clone(),
        });
        if marker_dir.is_dir() {
            let marker_path = marker_dir.join(
                crate::session::acp_session::switch_projection::PENDING_SWITCH_PROJECTION_FILE,
            );
            crate::session::storage::write_bytes_atomic(&marker_path, b"1")?;
        }
    }

    let copy_ms = t0.elapsed().as_millis() as u64;

    // Register the fork with the backend from a spawned task
    // The local fork works without it: all fork state is in session files on disk, and the backend learns of the session when the task completes
    // Spawning keeps the network round-trip (~200-400ms) off the critical path
    if let Some(am) = auth_manager {
        let sid = new_session_id.clone();
        // The child's RemoteSync waits on this before its first write, so this copy-time registration cannot
        // replace the child's live metadata (see remote/fork_barrier.rs)
        let registration = crate::remote::fork_barrier::begin(&sid);
        let cwd = request.new_cwd.clone();
        let parent = request.source_session_id.clone();
        let model = request.new_model_id.clone();
        let aid = agent_id.to_string();
        let session_agent_id = result.agent_id.clone();
        let native_form_latch = result.native_form_latch;
        tokio::spawn(async move {
            if let Err(e) = sync_forked_session_to_backend(
                &sid,
                &cwd,
                parent,
                model,
                &aid,
                session_agent_id.as_deref(),
                native_form_latch,
                am,
            )
            .await
            {
                tracing::warn!(
                    session_id = %sid,
                    error = %e,
                    "Failed to register forked session with backend (background)"
                );
            }
            drop(registration);
        });
    }

    let total_ms = t0.elapsed().as_millis() as u64;
    tracing::info!(
        target: FORK_LOG,
        session_id = %new_session_id,
        source_session = %request.source_session_id,
        copy_ms,
        total_ms,
        chat_copied = result.chat_messages_copied,
        updates_copied = result.updates_copied,
        "FORK_COPY: session data copied (backend sync spawned in background)"
    );

    Ok(ForkSessionResponse {
        new_session_id,
        chat_messages_copied: result.chat_messages_copied,
        updates_copied: result.updates_copied,
        plan_state_copied: result.plan_state_copied,
        new_cwd: request.new_cwd,
        parent_session_id: request.source_session_id,
        new_model_id: request.new_model_id,
    })
}

fn fork_export_metadata(
    cwd: &str,
    parent_session_id: String,
    model_id: Option<String>,
    session_agent_id: Option<&str>,
    native_form_latch: Option<crate::session::persistence::NativeFormLatch>,
) -> ExportedMetadata {
    let now = chrono::Utc::now().to_rfc3339();
    ExportedMetadata {
        title: None, // The title is generated later when the session runs
        cwd: cwd.to_string(),
        model_id,
        created_at: Some(now.clone()),
        updated_at: Some(now),
        total_messages: Some(0),
        parent_session_id: Some(parent_session_id),
        agent_id: session_agent_id.map(str::to_owned),
        session_kind: None,
        subagent_type: None,
        subagent_persona: None,
        subagent_role: None,
        fork_context_source: None,
        subagent_depth: None,
        title_is_manual: None,
        native_form_latch_raw: None,
        native_form_latch,
    }
}

/// Sync a forked session to the backend (for writeback mode).
async fn sync_forked_session_to_backend(
    session_id: &str,
    cwd: &str,
    parent_session_id: String,
    model_id: Option<String>,
    agent_id: &str,
    session_agent_id: Option<&str>,
    native_form_latch: Option<crate::session::persistence::NativeFormLatch>,
    auth_manager: std::sync::Arc<xai_grok_login::AuthManager>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    #[cfg(test)]
    let client = match crate::remote::client::test_backend_base_url_override() {
        Some(url) => BackendClient::with_base_url(url),
        None => BackendClient::new(),
    }
    .with_auth_manager(auth_manager);
    #[cfg(not(test))]
    let client = BackendClient::new().with_auth_manager(auth_manager);
    let metadata = fork_export_metadata(
        cwd,
        parent_session_id,
        model_id,
        session_agent_id,
        native_form_latch,
    );

    client
        .upsert_session(session_id, &metadata, agent_id)
        .await?;
    tracing::info!(
        session_id = %session_id,
        "Forked session registered with backend"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_fork_session_id_format() {
        let fork_id = generate_fork_session_id("abc123");

        assert_eq!(
            fork_id.len(),
            36,
            "Fork ID should be a standard UUID length"
        );
        assert!(
            uuid::Uuid::parse_str(&fork_id).is_ok(),
            "Fork ID should be a valid UUID"
        );
    }

    #[test]
    fn test_generate_fork_session_id_uniqueness() {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..100 {
            let fork_id = generate_fork_session_id("any-source");
            assert_eq!(fork_id.len(), 36);
            ids.insert(fork_id);
        }

        assert_eq!(ids.len(), 100, "All generated IDs should be unique");
    }

    #[test]
    fn test_generate_fork_session_id_constant_length() {
        let id1 = generate_fork_session_id("019c43b5-c4ae-7190-b058-693e24669ba9");
        let id2 = generate_fork_session_id(&id1);
        let id3 = generate_fork_session_id(&id2);

        assert_eq!(id1.len(), 36);
        assert_eq!(id2.len(), 36);
        assert_eq!(id3.len(), 36);
    }

    #[test]
    fn test_fork_session_request_serialization() {
        let request = ForkSessionRequest {
            source_session_id: "abc123".to_string(),
            source_cwd: "/old/project".to_string(),
            new_cwd: "/new/project".to_string(),
            new_session_id: Some("custom-session-id".to_string()),
            new_model_id: Some("grok-3".to_string()),
            target_prompt_index: None,
            ..Default::default()
        };

        let json = serde_json::to_string(&request).unwrap();
        let deserialized: ForkSessionRequest = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.source_session_id, "abc123");
        assert_eq!(deserialized.source_cwd, "/old/project");
        assert_eq!(deserialized.new_cwd, "/new/project");
        assert_eq!(
            deserialized.new_session_id,
            Some("custom-session-id".to_string())
        );
        assert_eq!(deserialized.new_model_id, Some("grok-3".to_string()));
    }

    #[test]
    fn test_fork_session_request_without_optional_fields() {
        let json = r#"{"sourceSessionId":"abc123","sourceCwd":"/old","newCwd":"/new"}"#;
        let deserialized: ForkSessionRequest = serde_json::from_str(json).unwrap();

        assert_eq!(deserialized.source_session_id, "abc123");
        assert_eq!(deserialized.new_session_id, None);
        assert_eq!(deserialized.new_model_id, None);
    }

    #[test]
    fn test_fork_session_response_serialization() {
        let response = ForkSessionResponse {
            new_session_id: "fork-abc123-12345678".to_string(),
            chat_messages_copied: 42,
            updates_copied: 156,
            plan_state_copied: true,
            new_cwd: "/new/project".to_string(),
            parent_session_id: "abc123".to_string(),
            new_model_id: Some("grok-3".to_string()),
        };

        let json = serde_json::to_string(&response).unwrap();
        let deserialized: ForkSessionResponse = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.new_session_id, "fork-abc123-12345678");
        assert_eq!(deserialized.chat_messages_copied, 42);
        assert_eq!(deserialized.updates_copied, 156);
        assert!(deserialized.plan_state_copied);
        assert_eq!(deserialized.new_cwd, "/new/project");
        assert_eq!(deserialized.parent_session_id, "abc123");
        assert_eq!(deserialized.new_model_id, Some("grok-3".to_string()));
    }

    #[test]
    fn test_fork_session_response_without_model_override() {
        let response = ForkSessionResponse {
            new_session_id: "fork-abc123-12345678".to_string(),
            chat_messages_copied: 42,
            updates_copied: 156,
            plan_state_copied: true,
            new_cwd: "/new/project".to_string(),
            parent_session_id: "abc123".to_string(),
            new_model_id: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(!json.contains("new_model_id"));
    }

    #[tokio::test]
    async fn fork_request_kind_materializes_on_child() {
        use crate::session::persistence::default_model_id;
        use crate::session::storage::StorageAdapter;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
        let source = Info {
            id: acp::SessionId::new("parent-kind"),
            cwd: "/src".to_string(),
        };
        adapter
            .init_session(&source, default_model_id())
            .await
            .unwrap();

        for (wire, expected) in [
            (Some("headless"), "headless"),
            (Some("fork"), "fork"),
            (None, "fork"),
        ] {
            let mut body = serde_json::json!({
                "sourceSessionId": source.id.to_string(),
                "sourceCwd": source.cwd,
                "newCwd": "/dst",
                "newSessionId": format!("child-{expected}-{}", wire.unwrap_or("omit")),
            });
            if let Some(kind) = wire
                && let Some(obj) = body.as_object_mut()
            {
                obj.insert("sessionKind".into(), serde_json::Value::String(kind.into()));
            }
            let request: ForkSessionRequest = serde_json::from_value(body).unwrap();
            let target = Info {
                id: acp::SessionId::new(request.new_session_id.clone().unwrap()),
                cwd: request.new_cwd.clone(),
            };
            adapter
                .copy_session_data(
                    &source,
                    &target,
                    CopySessionOptions {
                        parent_session_id: Some(request.source_session_id),
                        session_kind: request.session_kind,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let loaded = adapter.load_session(&target).await.unwrap();
            assert_eq!(
                loaded.summary.session_kind.as_deref(),
                Some(expected),
                "wire sessionKind={wire:?}"
            );
        }
    }

    #[test]
    fn fork_metadata_carries_given_latch_and_omits_none() {
        use crate::session::persistence::NativeFormLatch;

        let latched = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: Some(5),
        };
        let with_latch = fork_export_metadata(
            "/dst",
            "parent-1".to_string(),
            Some("grok-test".to_string()),
            Some("agent-1"),
            Some(latched),
        );
        assert_eq!(with_latch.native_form_latch, Some(latched));
        let with_latch_json = serde_json::to_value(&with_latch).unwrap();
        assert_eq!(
            with_latch_json.get("nativeFormLatch"),
            Some(&serde_json::json!({
                "d2_sent_since_cut": true,
                "thinking_cut_after_item": 5,
            }))
        );

        let without_latch = fork_export_metadata(
            "/dst",
            "parent-2".to_string(),
            None,
            None,
            None,
        );
        assert_eq!(without_latch.native_form_latch, None);
        let without_latch_json = serde_json::to_value(&without_latch).unwrap();
        assert!(without_latch_json.get("nativeFormLatch").is_none());
    }

    #[tokio::test]
    async fn copy_session_data_returns_child_native_form_latch() {
        use crate::session::persistence::{NativeFormLatch, default_model_id};
        use crate::session::storage::StorageAdapter;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());

        let latched = NativeFormLatch {
            d2_sent_since_cut: true,
            thinking_cut_after_item: Some(3),
        };
        let latched_source = Info {
            id: acp::SessionId::new("parent-latched"),
            cwd: "/src".to_string(),
        };
        adapter
            .init_session(&latched_source, default_model_id())
            .await
            .unwrap();
        adapter
            .update_native_form_latch(&latched_source, latched)
            .await
            .unwrap();
        let latched_target = Info {
            id: acp::SessionId::new("child-latched"),
            cwd: "/dst".to_string(),
        };
        let latched_res = adapter
            .copy_session_data(
                &latched_source,
                &latched_target,
                CopySessionOptions {
                    parent_session_id: Some(latched_source.id.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(latched_res.native_form_latch, Some(latched));

        let unlatched_source = Info {
            id: acp::SessionId::new("parent-none"),
            cwd: "/src".to_string(),
        };
        let mut summary = adapter
            .init_session(&unlatched_source, default_model_id())
            .await
            .unwrap();
        summary.native_form_latch = None;
        adapter
            .write_summary_sync(&unlatched_source, &summary)
            .unwrap();
        let unlatched_target = Info {
            id: acp::SessionId::new("child-none"),
            cwd: "/dst".to_string(),
        };
        let unlatched_res = adapter
            .copy_session_data(
                &unlatched_source,
                &unlatched_target,
                CopySessionOptions {
                    parent_session_id: Some(unlatched_source.id.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(unlatched_res.native_form_latch, None);
    }
}
