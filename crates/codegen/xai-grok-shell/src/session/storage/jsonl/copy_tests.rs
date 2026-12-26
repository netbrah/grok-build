use crate::sampling::ConversationItem;
use crate::session::SessionTranscriptReader;
use crate::session::info::Info;
use crate::session::persistence::default_model_id;
use crate::session::storage::{
    CopySessionOptions, JsonlStorageAdapter, SessionUpdate, StorageAdapter,
};
use crate::tools::todo::TodoState;
use agent_client_protocol as acp;
use tempfile::TempDir;

fn fork_user_chunk(session_id: &str, text: &str, prompt_index: usize) -> SessionUpdate {
    let chunk = acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
        text.to_string(),
    )))
    .meta(
        serde_json::json!({ "promptIndex": prompt_index })
            .as_object()
            .cloned(),
    );
    SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
        acp::SessionId::new(session_id),
        acp::SessionUpdate::UserMessageChunk(chunk),
    )))
}

fn fork_agent_chunk(session_id: &str, text: &str) -> SessionUpdate {
    SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
        acp::SessionId::new(session_id),
        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
            acp::TextContent::new(text.to_string()),
        ))),
    )))
}

fn fork_rewind_marker(session_id: &str, target_prompt_index: usize) -> SessionUpdate {
    use crate::extensions::notification::{
        SessionNotification as XaiSessionNotification, SessionUpdate as XaiSessionUpdateType,
    };
    SessionUpdate::Xai(Box::new(XaiSessionNotification {
        session_id: acp::SessionId::new(session_id),
        update: XaiSessionUpdateType::RewindMarker {
            target_prompt_index,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        },
        meta: None,
    }))
}

fn chat_user(text: &str, prompt_index: usize) -> ConversationItem {
    let mut item = ConversationItem::user(text);
    item.set_prompt_index(prompt_index);
    item
}

/// Fork truncation targets the live branch (dead-branch runs from a prior rewind overlap its stamps, since indices are branch-local).
/// Prompt N is kept inclusive in both the updates and chat (model-context) files.
#[tokio::test]
async fn copy_session_data_fork_truncates_live_branch_inclusive() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let sid = "src-rewound";
    let source_info = Info {
        id: acp::SessionId::new(sid),
        cwd: "/src".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    // Prompt 1 was rewound and retried: P1-dead/A1-dead is the dead branch.
    for update in [
        fork_user_chunk(sid, "P0", 0),
        fork_agent_chunk(sid, "A0"),
        fork_user_chunk(sid, "P1-dead", 1),
        fork_agent_chunk(sid, "A1-dead"),
        fork_rewind_marker(sid, 1),
        fork_user_chunk(sid, "P1b", 1),
        fork_agent_chunk(sid, "A1b"),
        fork_user_chunk(sid, "P2", 2),
    ] {
        adapter.append_update(&source_info, &update).await.unwrap();
    }
    for item in [
        chat_user("P0", 0),
        ConversationItem::assistant("A0"),
        chat_user("P1b", 1),
        ConversationItem::assistant("A1b"),
        chat_user("P2", 2),
    ] {
        adapter
            .append_chat_message(&source_info, &item)
            .await
            .unwrap();
    }

    let fork_at = |target: usize, fork_id: &str| {
        let target_info = Info {
            id: acp::SessionId::new(fork_id),
            cwd: "/src".to_string(),
        };
        let options = CopySessionOptions {
            target_prompt_index: Some(target),
            ..Default::default()
        };
        (target_info, options)
    };

    // Fork at live prompt 1: keeps P0, A0, P1b, A1b in both files
    // A raw run count would cut inside the dead branch instead
    let (target_info, options) = fork_at(1, "fork-at-1");
    let result = adapter
        .copy_session_data(&source_info, &target_info, options)
        .await
        .unwrap();
    assert_eq!(result.updates_copied, 4);
    assert_eq!(result.chat_messages_copied, 4);
    let loaded = adapter.load_session(&target_info).await.unwrap();
    let last = loaded.updates.last().unwrap();
    assert!(
        matches!(
            last,
            SessionUpdate::Acp(n) if matches!(
                &n.update,
                acp::SessionUpdate::AgentMessageChunk(c)
                    if matches!(&c.content, acp::ContentBlock::Text(t) if t.text == "A1b")
            )
        ),
        "fork must end at the live branch's A1b, got {last:?}"
    );

    // Prompt 0 is kept inclusive; an exclusive cut would copy an empty model context here
    let (target_info, options) = fork_at(0, "fork-at-0");
    let result = adapter
        .copy_session_data(&source_info, &target_info, options)
        .await
        .unwrap();
    assert_eq!(result.updates_copied, 2, "P0 + A0");
    assert_eq!(result.chat_messages_copied, 2, "P0 + A0 in model context");
}

/// Full forks keep only the accepted branch, including the retried prompt.
#[tokio::test]
async fn copy_session_data_without_prompt_target_keeps_only_accepted_updates() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let sid = "src-dead-branch";
    let source_info = Info {
        id: acp::SessionId::new(sid),
        cwd: "/src".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    for update in [
        fork_user_chunk(sid, "P0", 0),
        fork_agent_chunk(sid, "A0"),
        fork_user_chunk(sid, "P1-dead", 1),
        fork_rewind_marker(sid, 1),
        fork_user_chunk(sid, "P1b", 1),
    ] {
        adapter.append_update(&source_info, &update).await.unwrap();
    }

    let target_info = Info {
        id: acp::SessionId::new("fork-plain"),
        cwd: "/src".to_string(),
    };
    let result = adapter
        .copy_session_data(&source_info, &target_info, CopySessionOptions::default())
        .await
        .unwrap();
    assert_eq!(result.updates_copied, 3);
    let view = SessionTranscriptReader::open(&adapter.session_dir(&target_info)).unwrap();
    let text = std::str::from_utf8(view.bytes("updates.jsonl").unwrap()).unwrap();
    assert!(text.contains("P1b"));
    assert!(!text.contains("P1-dead"));
    assert!(!text.contains("rewind_marker"));
}

fn push_update(bytes: &mut Vec<u8>, update: SessionUpdate) {
    let envelope = crate::session::storage::SessionUpdateEnvelope::from_update(&update).unwrap();
    serde_json::to_writer(&mut *bytes, &envelope).unwrap();
    bytes.push(b'\n');
}

#[test]
fn copy_session_data_skips_torn_updates_lines() {
    let mut bytes = Vec::new();
    push_update(&mut bytes, fork_user_chunk("src", "P0", 0));
    push_update(&mut bytes, fork_agent_chunk("src", "A0"));
    bytes.extend_from_slice(b"{torn\n\xff\xfe\n");
    push_update(&mut bytes, fork_user_chunk("src", "P1", 1));
    let id = acp::SessionId::new("child");
    for (target, count) in [(None, 3), (Some(0), 2)] {
        let result =
            super::copy_updates_streaming(std::path::Path::new("source"), &bytes, &id, target)
                .unwrap();
        assert_eq!(result.count, count);
        let text = std::str::from_utf8(&result.bytes).unwrap();
        assert_eq!(text.lines().count(), count);
        assert!(text.contains("child"));
        assert!(!text.contains("torn"));
    }
}

/// A torn line inside a multi-chunk user run ends the run during the prompt cut, so the second chunk opens a new counted turn.
/// Replay counts raw lines the same way; this test pins the boundary so a classifier change is deliberate.
#[test]
fn torn_line_inside_user_run_splits_the_run_for_prompt_cut() {
    let sid = "src-torn-mid-run";
    let mut bytes = Vec::new();

    for update in [
        fork_user_chunk(sid, "P0", 0),
        fork_agent_chunk(sid, "A0"),
        fork_user_chunk(sid, "P1a", 1),
    ] {
        push_update(&mut bytes, update);
    }
    bytes.extend_from_slice(b"{torn mid-run\n");
    for update in [
        fork_user_chunk(sid, "P1b", 1),
        fork_agent_chunk(sid, "A1"),
        fork_user_chunk(sid, "P2", 2),
    ] {
        push_update(&mut bytes, update);
    }
    let result = super::copy_updates_streaming(
        std::path::Path::new("source"),
        &bytes,
        &acp::SessionId::new("child"),
        Some(1),
    )
    .unwrap();
    assert_eq!(result.count, 3, "P0 + A0 + P1a");
    assert!(!std::str::from_utf8(&result.bytes).unwrap().contains("P1b"));
}

fn create_test_chat_messages() -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("Hello world"),
        ConversationItem::user("How are you?"),
        ConversationItem::user("Test message"),
    ]
}

fn create_test_notification() -> acp::SessionNotification {
    acp::SessionNotification::new(
        acp::SessionId::new("test-session-123"),
        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
            acp::TextContent::new("Test response".to_string()),
        ))),
    )
}

fn create_test_plan_state() -> TodoState {
    TodoState::default()
}

#[tokio::test]
async fn copy_session_data_copies_compaction_segments_when_enabled() {
    use crate::extensions::notification::CompactionSegmentFile;
    use xai_grok_sampling_types::ConversationItem;

    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("seg-src"),
        cwd: "/source/workspace".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    for msg in &create_test_chat_messages() {
        adapter
            .append_chat_message(&source_info, msg)
            .await
            .unwrap();
    }

    // Two compaction segments produce compaction/{segment_000.md, segment_001.md, INDEX.md}
    let seg = |s: &str| CompactionSegmentFile {
        items: vec![ConversationItem::user("a"), ConversationItem::user("b")],
        summary: s.to_string(),
        detail: xai_chat_state::CompactionDetail::Verbose,
        timestamp: "2026-01-01T00:00:00Z".to_string(),
    };
    adapter
        .write_compaction_segment(&source_info, &seg("first"))
        .await
        .unwrap();
    adapter
        .write_compaction_segment(&source_info, &seg("second"))
        .await
        .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("seg-dst"),
        cwd: "/target/workspace".to_string(),
    };
    let result = adapter
        .copy_session_data(
            &source_info,
            &target_info,
            CopySessionOptions {
                copy_compaction_segments: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.compaction_segments_copied, 3);

    let dst = adapter
        .session_dir(&target_info)
        .join(xai_compaction_transcript::COMPACTION_DIR);
    assert!(dst.join("segment_000.md").is_file());
    assert!(dst.join("segment_001.md").is_file());
    assert!(dst.join("INDEX.md").is_file());
    assert!(
        std::fs::read_to_string(dst.join("segment_000.md"))
            .unwrap()
            .contains("# HISTORICAL -- DO NOT EDIT")
    );

    let target2 = Info {
        id: acp::SessionId::new("seg-dst-default"),
        cwd: "/target2/workspace".to_string(),
    };
    let result2 = adapter
        .copy_session_data(&source_info, &target2, CopySessionOptions::default())
        .await
        .unwrap();
    assert_eq!(result2.compaction_segments_copied, 0);
    assert!(
        !adapter
            .session_dir(&target2)
            .join(xai_compaction_transcript::COMPACTION_DIR)
            .exists()
    );
}

fn checkpoint_record(id: &str) -> SessionUpdate {
    checkpoint_record_with_path(id, &format!("compaction_checkpoints/{id}.json"))
}

fn checkpoint_record_with_path(id: &str, checkpoint_file: &str) -> SessionUpdate {
    use crate::extensions::notification::{
        CompactionCheckpointInfo, SessionNotification as XaiSessionNotification,
        SessionUpdate as XaiSessionUpdateType,
    };
    SessionUpdate::Xai(Box::new(XaiSessionNotification {
        session_id: acp::SessionId::new("ckpt-src"),
        update: XaiSessionUpdateType::CompactionCheckpoint(Box::new(CompactionCheckpointInfo {
            checkpoint_id: id.to_string(),
            prompt_index_at_compaction: 1,
            checkpoint_file: checkpoint_file.to_string(),
            auto_continue: None,
            schema_version: 1,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        })),
        meta: None,
    }))
}

/// A user message chunk stamped with `_meta.promptIndex` so `truncate_for_prompt_by` counts it as a turn.
fn prompt_user_chunk(text: &str, prompt_index: usize) -> SessionUpdate {
    SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
        acp::SessionId::new("ckpt-src"),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                text.to_string(),
            )))
            .meta(
                serde_json::json!({ "promptIndex": prompt_index })
                    .as_object()
                    .cloned(),
            ),
        ),
    )))
}

async fn write_checkpoint_file(adapter: &JsonlStorageAdapter, info: &Info, id: &str) {
    use crate::extensions::notification::CompactionCheckpointFile;
    adapter
        .write_compaction_checkpoint(
            info,
            &CompactionCheckpointFile {
                checkpoint_id: id.to_string(),
                prompt_index_at_compaction: 1,
                compacted_history: vec![],
                schema_version: 1,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                original_user_info: None,
                reread_file_paths: vec![],
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn copy_session_data_copies_referenced_compaction_checkpoints() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("ckpt-src"),
        cwd: "/source/workspace".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    // Two records referencing the same file (e.g. a chained fork) must still produce one copy.
    for _ in 0..2 {
        adapter
            .append_update(
                &source_info,
                &checkpoint_record("591c43cc-6a91-4204-a35c-f8f1cd7098a0"),
            )
            .await
            .unwrap();
    }
    write_checkpoint_file(
        &adapter,
        &source_info,
        "591c43cc-6a91-4204-a35c-f8f1cd7098a0",
    )
    .await;

    let target_info = Info {
        id: acp::SessionId::new("ckpt-dst"),
        cwd: "/target/workspace".to_string(),
    };
    let result = adapter
        .copy_session_data(&source_info, &target_info, CopySessionOptions::default())
        .await
        .unwrap();

    assert_eq!(result.compaction_checkpoints_copied, 1);
    assert_eq!(
        result.updates_copied, 2,
        "checkpoint records must be copied"
    );
    let rel = "compaction_checkpoints/591c43cc-6a91-4204-a35c-f8f1cd7098a0.json";
    let dst = SessionTranscriptReader::open(&adapter.session_dir(&target_info)).unwrap();
    let src = SessionTranscriptReader::open(&adapter.session_dir(&source_info)).unwrap();
    let copied = dst.bytes(rel).unwrap();
    let original = src.bytes(rel).unwrap();
    assert_eq!(copied, original, "checkpoint file must be copied verbatim");
}

#[tokio::test]
async fn fork_filter_copy_skips_compaction_checkpoints() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("ckpt-src"),
        cwd: "/source/workspace".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    adapter
        .append_update(
            &source_info,
            &checkpoint_record("591c43cc-6a91-4204-a35c-f8f1cd7098a0"),
        )
        .await
        .unwrap();
    write_checkpoint_file(
        &adapter,
        &source_info,
        "591c43cc-6a91-4204-a35c-f8f1cd7098a0",
    )
    .await;

    let target_info = Info {
        id: acp::SessionId::new("ckpt-dst"),
        cwd: "/target/workspace".to_string(),
    };
    // fork_filter clears the copied updates, so no record survives and no checkpoint file should come along
    let result = adapter
        .copy_session_data(
            &source_info,
            &target_info,
            CopySessionOptions {
                fork_filter: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(result.compaction_checkpoints_copied, 0);
    assert_eq!(
        result.updates_copied, 0,
        "fork_filter clears the transcript"
    );
    assert!(
        !SessionTranscriptReader::open(&adapter.session_dir(&target_info))
            .unwrap()
            .files()
            .any(|(name, _)| name.starts_with("compaction_checkpoints/"))
    );
}

#[tokio::test]
async fn target_prompt_index_truncation_gates_checkpoint_copy() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("ckpt-src"),
        cwd: "/source/workspace".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    for update in [
        prompt_user_chunk("P0", 0),
        checkpoint_record("591c43cc-6a91-4204-a35c-f8f1cd7098a1"),
        prompt_user_chunk("P1", 1),
        prompt_user_chunk("P2", 2),
        checkpoint_record("591c43cc-6a91-4204-a35c-f8f1cd7098a2"),
    ] {
        adapter.append_update(&source_info, &update).await.unwrap();
    }
    write_checkpoint_file(
        &adapter,
        &source_info,
        "591c43cc-6a91-4204-a35c-f8f1cd7098a1",
    )
    .await;
    write_checkpoint_file(
        &adapter,
        &source_info,
        "591c43cc-6a91-4204-a35c-f8f1cd7098a2",
    )
    .await;

    let target_info = Info {
        id: acp::SessionId::new("ckpt-dst"),
        cwd: "/target/workspace".to_string(),
    };
    // Truncating to prompt 0 keeps [P0, ckpt-early] and drops the rest.
    let result = adapter
        .copy_session_data(
            &source_info,
            &target_info,
            CopySessionOptions {
                target_prompt_index: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(result.compaction_checkpoints_copied, 1);
    let dst = SessionTranscriptReader::open(&adapter.session_dir(&target_info)).unwrap();
    assert!(
        dst.bytes("compaction_checkpoints/591c43cc-6a91-4204-a35c-f8f1cd7098a1.json")
            .is_some(),
        "record before the cut keeps its checkpoint file"
    );
    assert!(
        dst.bytes("compaction_checkpoints/591c43cc-6a91-4204-a35c-f8f1cd7098a2.json")
            .is_none(),
        "record after the cut must not pull its checkpoint file"
    );
}

#[tokio::test]
async fn dangling_checkpoint_record_copies_without_file() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("ckpt-src"),
        cwd: "/source/workspace".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    // The record is present but its file was never written: the source was already broken
    adapter
        .append_update(
            &source_info,
            &checkpoint_record("591c43cc-6a91-4204-a35c-f8f1cd7098a3"),
        )
        .await
        .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("ckpt-dst"),
        cwd: "/target/workspace".to_string(),
    };
    let result = adapter
        .copy_session_data(&source_info, &target_info, CopySessionOptions::default())
        .await
        .unwrap();

    assert_eq!(result.compaction_checkpoints_copied, 0);
    assert_eq!(result.updates_copied, 1, "the record itself still copies");
    assert!(
        !SessionTranscriptReader::open(&adapter.session_dir(&target_info))
            .unwrap()
            .files()
            .any(|(name, _)| name.starts_with("compaction_checkpoints/"))
    );
}

#[tokio::test]
async fn checkpoint_record_with_non_checkpoint_path_is_not_copied() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("ckpt-src"),
        cwd: "/source/workspace".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    // A doctored record addressing another session file: copying it would clobber the target's rewritten updates.jsonl with raw source bytes
    adapter
        .append_update(
            &source_info,
            &checkpoint_record_with_path("ckpt-evil", "updates.jsonl"),
        )
        .await
        .unwrap();
    // A real checkpoint dir is present so the path-shape guard (not the missing-dir guard) is what rejects the record
    std::fs::create_dir_all(
        adapter
            .session_dir(&source_info)
            .join("compaction_checkpoints"),
    )
    .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("ckpt-dst"),
        cwd: "/target/workspace".to_string(),
    };
    let result = adapter
        .copy_session_data(&source_info, &target_info, CopySessionOptions::default())
        .await
        .unwrap();

    assert_eq!(result.compaction_checkpoints_copied, 0);
    // The target updates must keep the transformed record (session id rewritten to the fork), not the source file's raw bytes
    let loaded = adapter.load_session(&target_info).await.unwrap();
    assert_eq!(loaded.updates.len(), 1);
    let Some(update) = loaded.updates.first() else {
        panic!("expected an update: {:?}", loaded.updates);
    };
    match update {
        SessionUpdate::Xai(notification) => {
            assert_eq!(notification.session_id.0.as_ref(), "ckpt-dst");
        }
        other => panic!("Expected Xai update, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_checkpoint_file_is_not_copied() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("ckpt-src"),
        cwd: "/source/workspace".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    adapter
        .append_update(
            &source_info,
            &checkpoint_record("591c43cc-6a91-4204-a35c-f8f1cd7098a0"),
        )
        .await
        .unwrap();
    // Plant a symlink where the checkpoint file should be: the copy must not follow it out of the session directory
    let ckpt_dir = adapter
        .session_dir(&source_info)
        .join("compaction_checkpoints");
    std::fs::create_dir_all(&ckpt_dir).unwrap();
    let outside = temp_dir.path().join("outside.json");
    std::fs::write(&outside, b"outside bytes").unwrap();
    std::os::unix::fs::symlink(
        &outside,
        ckpt_dir.join("591c43cc-6a91-4204-a35c-f8f1cd7098a0.json"),
    )
    .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("ckpt-dst"),
        cwd: "/target/workspace".to_string(),
    };
    let result = adapter
        .copy_session_data(&source_info, &target_info, CopySessionOptions::default())
        .await
        .unwrap();

    assert_eq!(result.compaction_checkpoints_copied, 0);
    assert!(
        !SessionTranscriptReader::open(&adapter.session_dir(&target_info))
            .unwrap()
            .files()
            .any(|(name, _)| name.starts_with("compaction_checkpoints/"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_checkpoint_dir_is_not_copied() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("ckpt-src"),
        cwd: "/source/workspace".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    adapter
        .append_update(
            &source_info,
            &checkpoint_record("591c43cc-6a91-4204-a35c-f8f1cd7098a0"),
        )
        .await
        .unwrap();
    // Plant the whole compaction_checkpoints dir as a symlink to an outside dir holding a matching .json: nothing may be copied
    let outside_dir = temp_dir.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(
        outside_dir.join("591c43cc-6a91-4204-a35c-f8f1cd7098a0.json"),
        b"outside bytes",
    )
    .unwrap();
    std::os::unix::fs::symlink(
        &outside_dir,
        adapter
            .session_dir(&source_info)
            .join("compaction_checkpoints"),
    )
    .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("ckpt-dst"),
        cwd: "/target/workspace".to_string(),
    };
    let result = adapter
        .copy_session_data(&source_info, &target_info, CopySessionOptions::default())
        .await
        .unwrap();

    assert_eq!(result.compaction_checkpoints_copied, 0);
    assert!(
        !SessionTranscriptReader::open(&adapter.session_dir(&target_info))
            .unwrap()
            .files()
            .any(|(name, _)| name.starts_with("compaction_checkpoints/"))
    );
}

#[tokio::test]
async fn copy_session_data_basic() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("source-session-123"),
        cwd: "/source/workspace".to_string(),
    };

    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    let messages = create_test_chat_messages();
    for msg in &messages {
        adapter
            .append_chat_message(&source_info, msg)
            .await
            .unwrap();
    }

    let notification = create_test_notification();
    adapter
        .append_update(&source_info, &SessionUpdate::Acp(Box::new(notification)))
        .await
        .unwrap();

    let plan_state = create_test_plan_state();
    adapter
        .write_plan_state(&source_info, &plan_state)
        .await
        .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("fork-source-session-123-abcd1234"),
        cwd: "/target/workspace".to_string(),
    };

    let options = CopySessionOptions {
        parent_session_id: Some("source-session-123".to_string()),
        new_model_id: None,
        target_prompt_index: None,
        ..Default::default()
    };
    let result = adapter
        .copy_session_data(&source_info, &target_info, options)
        .await
        .unwrap();

    assert_eq!(result.chat_messages_copied, 3);
    assert_eq!(result.updates_copied, 1);
    assert!(result.plan_state_copied);

    let loaded = adapter.load_session(&target_info).await.unwrap();
    assert_eq!(loaded.summary.info.id, target_info.id);
    assert_eq!(loaded.summary.info.cwd, "/target/workspace");
    assert_eq!(loaded.summary.session_kind.as_deref(), Some("fork"));
    assert_eq!(
        loaded.summary.parent_session_id,
        Some("source-session-123".to_string())
    );
    assert!(loaded.summary.forked_at.is_some());
    assert_eq!(loaded.chat_history.len(), 3);
    assert_eq!(loaded.updates.len(), 1);
    let Some(update) = loaded.updates.first() else {
        panic!("expected an update: {:?}", loaded.updates);
    };
    match update {
        SessionUpdate::Acp(notification) => {
            assert_eq!(
                notification.session_id.0.as_ref(),
                "fork-source-session-123-abcd1234"
            );
        }
        _ => panic!("Expected ACP update"),
    }
    assert!(loaded.plan_state.is_some());
}

#[tokio::test]
async fn explicit_fork_of_legacy_id_preserves_case_and_validates_the_target() {
    let home = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(home.path().to_path_buf());
    let source = Info {
        id: acp::SessionId::new("Legacy-Source"),
        cwd: "/src".into(),
    };
    let legacy = home
        .path()
        .join("sessions")
        .join(crate::util::grok_home::encode_cwd_dirname(&source.cwd))
        .join(source.id.0.as_ref());
    std::fs::create_dir_all(&legacy).unwrap();
    crate::session::storage::search_content::write_test_summary(
        &legacy,
        source.id.0.as_ref(),
        &source.cwd,
    );
    let mut chat = serde_json::to_vec(&chat_user("legacy content", 0)).unwrap();
    chat.push(b'\n');
    std::fs::write(legacy.join("chat_history.jsonl"), &chat).unwrap();
    let mut child = Info {
        id: acp::SessionId::new("Not-Canonical"),
        cwd: "/dst".into(),
    };
    let error = adapter
        .copy_session_data(&source, &child, Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(!adapter.session_dir(&child).exists());
    child.id = acp::SessionId::new("canonical-fork");
    let options = CopySessionOptions {
        parent_session_id: Some(source.id.to_string()),
        ..Default::default()
    };
    adapter
        .copy_session_data(&source, &child, options)
        .await
        .unwrap();
    let view = SessionTranscriptReader::open(&adapter.session_dir(&child)).unwrap();
    assert_eq!(
        view.summary().unwrap().parent_session_id.as_deref(),
        Some("Legacy-Source")
    );
    assert_eq!(
        view.chat_history().unwrap()[0].text_content(),
        "legacy content"
    );
    assert_eq!(
        std::fs::read(legacy.join("chat_history.jsonl")).unwrap(),
        chat
    );
    assert!(!adapter.session_dir(&source).exists());
}

#[tokio::test]
async fn resident_fork_uses_one_snapshot_even_if_parent_advances() {
    let home = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(home.path().to_path_buf());
    let source = Info {
        id: acp::SessionId::new("pinned-source"),
        cwd: "/src".into(),
    };
    let target = Info {
        id: acp::SessionId::new("pinned-child"),
        cwd: "/dst".into(),
    };
    adapter
        .init_session(&source, default_model_id())
        .await
        .unwrap();
    adapter
        .update_session_title(&source, "before".into())
        .await
        .unwrap();
    adapter
        .append_chat_message(&source, &chat_user("first", 0))
        .await
        .unwrap();
    adapter
        .append_update(&source, &fork_user_chunk("pinned-source", "first", 0))
        .await
        .unwrap();
    adapter
        .append_chat_message(&source, &chat_user("discarded", 1))
        .await
        .unwrap();
    adapter
        .append_update(&source, &fork_user_chunk("pinned-source", "discarded", 1))
        .await
        .unwrap();
    let previous = adapter.sync_and_pin(&source).await.unwrap();
    let history = previous.chat_history().unwrap();
    crate::session::storage::journal_v2::force_roll(&adapter.session_dir(&source)).unwrap();
    adapter
        .checked_replace(
            &source,
            xai_chat_state::CompactionSnapshot::of(&history),
            vec![chat_user("first", 0)],
            Some(1),
        )
        .await
        .unwrap();
    adapter.close_writer(&source).await.unwrap();
    let snapshot = adapter.sync_and_pin(&source).await.unwrap();
    assert_ne!(previous.active_segment(), snapshot.active_segment());
    assert_eq!(previous.chat_history().unwrap().len(), 2);

    adapter
        .update_session_title(&source, "after".into())
        .await
        .unwrap();
    adapter
        .append_chat_message(&source, &chat_user("second", 1))
        .await
        .unwrap();
    adapter
        .append_update(&source, &fork_user_chunk("pinned-source", "second", 1))
        .await
        .unwrap();
    let (shared, _) = crate::session::export::ExportedSession::from_local_session(
        &source,
        Some(snapshot.clone()),
    )
    .await
    .unwrap();
    assert_eq!(shared.metadata.title.as_deref(), Some("before"));
    assert_eq!(shared.messages.len(), 1);
    let message = &shared.messages.first().unwrap().content;
    assert!(message.contains("first"));
    assert!(!message.contains("discarded") && !message.contains("second"));
    adapter
        .copy_session_snapshot(&source, &target, Default::default(), snapshot)
        .unwrap();
    let child = adapter.load_session(&target).await.unwrap();
    assert_eq!(child.summary.generated_title.as_deref(), Some("before"));
    assert_eq!(child.chat_history.len(), 1);
    assert_eq!(child.updates.len(), 1);
    assert!(
        child
            .chat_history
            .first()
            .unwrap()
            .text_content()
            .contains("first")
    );
    let child_view = SessionTranscriptReader::open(&adapter.session_dir(&target)).unwrap();
    for name in ["updates.jsonl", "chat_history.jsonl"] {
        let text = std::str::from_utf8(child_view.bytes(name).unwrap()).unwrap();
        assert!(text.contains("first"));
        assert!(!text.contains("discarded") && !text.contains("second"));
    }
    let parent = adapter.load_session(&source).await.unwrap();
    assert_eq!(parent.chat_history.len(), 2);
    assert_eq!(parent.updates.len(), 2);
    assert_eq!(parent.summary.generated_title.as_deref(), Some("after"));
}

#[tokio::test]
async fn fork_mints_identity_without_copying_source_agent() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let source_info = Info {
        id: acp::SessionId::new("source-identity"),
        cwd: "/source/workspace".to_string(),
    };
    let mut source = adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    source.agent_id = Some(xai_message_delivery_core::AgentId::mint(0x11).to_string());
    source.attempt_id = Some(xai_message_delivery_core::AttemptId::mint(0x22).to_string());
    adapter.write_summary_sync(&source_info, &source).unwrap();

    let target_info = Info {
        id: acp::SessionId::new("fork-identity"),
        cwd: "/target/workspace".to_string(),
    };
    adapter
        .copy_session_data(
            &source_info,
            &target_info,
            CopySessionOptions {
                mint_session_identity: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let forked = adapter.load_session(&target_info).await.unwrap().summary;
    assert_ne!(forked.agent_id, source.agent_id);
    assert_ne!(forked.attempt_id, source.attempt_id);
    assert!(
        forked
            .agent_id
            .as_deref()
            .and_then(xai_message_delivery_core::AgentId::parse)
            .is_some()
    );
    assert!(
        forked
            .attempt_id
            .as_deref()
            .and_then(xai_message_delivery_core::AttemptId::parse)
            .is_some()
    );
}

#[tokio::test]
async fn copy_session_data_without_plan() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("source-no-plan"),
        cwd: "/source/workspace".to_string(),
    };

    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    adapter
        .append_chat_message(&source_info, &ConversationItem::user("Hello"))
        .await
        .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("fork-source-no-plan-12345678"),
        cwd: "/target/workspace".to_string(),
    };

    let result = adapter
        .copy_session_data(&source_info, &target_info, Default::default())
        .await
        .unwrap();

    assert_eq!(result.chat_messages_copied, 1);
    assert_eq!(result.updates_copied, 0);
    assert!(!result.plan_state_copied);

    let loaded = adapter.load_session(&target_info).await.unwrap();
    assert!(loaded.plan_state.is_none());
}

#[tokio::test]
async fn copy_session_data_transforms_xai_updates() {
    use crate::extensions::notification::{
        DiffContent, SessionNotification as XaiSessionNotification,
        SessionUpdate as XaiSessionUpdateType,
    };

    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("source-xai"),
        cwd: "/source".to_string(),
    };

    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    let xai_notification = XaiSessionNotification {
        session_id: acp::SessionId::new("source-xai"),
        update: XaiSessionUpdateType::DiffReview {
            content: vec![DiffContent {
                diff: acp::Diff::new(std::path::PathBuf::from("/test/file.rs"), "new".to_string())
                    .old_text(Some("old".to_string())),
            }],
        },
        meta: None,
    };
    adapter
        .append_update(
            &source_info,
            &SessionUpdate::Xai(Box::new(xai_notification)),
        )
        .await
        .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("fork-source-xai-abcd1234"),
        cwd: "/target".to_string(),
    };

    adapter
        .copy_session_data(&source_info, &target_info, Default::default())
        .await
        .unwrap();

    let loaded = adapter.load_session(&target_info).await.unwrap();
    let Some(update) = loaded.updates.first() else {
        panic!("expected an update: {:?}", loaded.updates);
    };
    match update {
        SessionUpdate::Xai(notification) => {
            assert_eq!(
                notification.session_id.0.as_ref(),
                "fork-source-xai-abcd1234"
            );
        }
        _ => panic!("Expected xAI update"),
    }
}

#[tokio::test]
async fn copy_session_data_source_not_found() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("nonexistent"),
        cwd: "/nonexistent".to_string(),
    };

    let target_info = Info {
        id: acp::SessionId::new("fork-nonexistent-abcd1234"),
        cwd: "/target".to_string(),
    };

    let result = adapter
        .copy_session_data(&source_info, &target_info, Default::default())
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn copy_session_data_with_model_override() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("source-model-test"),
        cwd: "/source".to_string(),
    };

    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("fork-model-test"),
        cwd: "/target".to_string(),
    };

    let options = CopySessionOptions {
        parent_session_id: Some("source-model-test".to_string()),
        new_model_id: Some("grok-3".to_string()),
        target_prompt_index: None,
        ..Default::default()
    };
    adapter
        .copy_session_data(&source_info, &target_info, options)
        .await
        .unwrap();

    let loaded = adapter.load_session(&target_info).await.unwrap();
    assert_eq!(loaded.summary.current_model_id.0.as_ref(), "grok-3");
    assert_eq!(
        loaded.summary.parent_session_id,
        Some("source-model-test".to_string())
    );
}

#[tokio::test]
async fn copy_session_data_skips_tool_state_directory() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());

    let source_info = Info {
        id: acp::SessionId::new("source-dir-tool-state"),
        cwd: "/source/project".to_string(),
    };

    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    adapter
        .append_chat_message(&source_info, &ConversationItem::user("Hello"))
        .await
        .unwrap();

    let source_dir = adapter.session_dir(&source_info);
    std::fs::create_dir_all(source_dir.join("tool_state.json").join("terminal")).unwrap();

    let target_info = Info {
        id: acp::SessionId::new("fork-dir-tool-state"),
        cwd: "/target/worktree".to_string(),
    };

    let result = adapter
        .copy_session_data(&source_info, &target_info, Default::default())
        .await
        .unwrap();

    assert!(!result.tool_state_copied);
    assert!(
        !adapter
            .session_dir(&target_info)
            .join("tool_state.json")
            .is_file()
    );
}

#[tokio::test]
async fn copy_fork_provenance_persisted_in_summary() {
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source_info = Info {
        id: acp::SessionId::new("src-prov"),
        cwd: "/src".to_string(),
    };
    let target_info = Info {
        id: acp::SessionId::new("tgt-prov"),
        cwd: "/tgt".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    let options = CopySessionOptions {
        parent_session_id: Some("src-prov".to_string()),
        session_kind: Some("subagent_fork".to_string()),
        fork_context_source: Some("forked".to_string()),
        fork_parent_prompt_id: Some("prompt-42".to_string()),
        ..Default::default()
    };
    adapter
        .copy_session_data(&source_info, &target_info, options)
        .await
        .unwrap();

    let data = adapter.load_session(&target_info).await.unwrap();
    assert_eq!(data.summary.session_kind.as_deref(), Some("subagent_fork"));
    assert_eq!(data.summary.fork_context_source.as_deref(), Some("forked"));
    assert_eq!(
        data.summary.fork_parent_prompt_id.as_deref(),
        Some("prompt-42")
    );
}

#[tokio::test]
async fn copy_session_data_inherits_source_summary_fields() {
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source_info = Info {
        id: acp::SessionId::new("src-inherit"),
        cwd: "/src".to_string(),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();
    adapter
        .update_git_head(
            &source_info,
            Some("abc123".into()),
            Some("feature-branch".into()),
        )
        .await
        .unwrap();
    // Set the profile on disk so the assertion is independent of the process-global configured profile
    let mut src_summary = adapter.load_summary(&source_info).await.unwrap();
    src_summary.sandbox_profile = Some("workspace".to_string());
    adapter
        .write_summary_sync(&source_info, &src_summary)
        .unwrap();

    let target_info = Info {
        id: acp::SessionId::new("tgt-inherit"),
        cwd: "/tgt".to_string(),
    };
    adapter
        .copy_session_data(&source_info, &target_info, CopySessionOptions::default())
        .await
        .unwrap();

    let loaded = adapter.load_summary(&target_info).await.unwrap();
    assert_eq!(loaded.head_commit.as_deref(), Some("abc123"));
    assert_eq!(loaded.head_branch.as_deref(), Some("feature-branch"));
    assert_eq!(loaded.sandbox_profile.as_deref(), Some("workspace"));
}

fn worktree_target_cwd(home: &std::path::Path) -> String {
    let cwd = home
        .join("worktrees")
        .join("xai")
        .join("fix-bug")
        .join("src");
    std::fs::create_dir_all(&cwd).unwrap();
    cwd.to_string_lossy().into_owned()
}

#[tokio::test]
#[serial_test::serial]
async fn fork_with_default_kind_into_worktree_cwd_stamps_worktree_identity() {
    let home = TempDir::new().unwrap();
    let _env = xai_grok_test_support::EnvGuard::set("GROK_HOME", home.path());
    let adapter = JsonlStorageAdapter::with_root(home.path().join("sessions-root"));
    let source_info = Info {
        id: acp::SessionId::new("src-plain-fork"),
        cwd: "/src".to_string(),
    };
    let target_info = Info {
        id: acp::SessionId::new("tgt-in-worktree"),
        cwd: worktree_target_cwd(home.path()),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    adapter
        .copy_session_data(&source_info, &target_info, CopySessionOptions::default())
        .await
        .unwrap();

    let summary = adapter.load_summary(&target_info).await.unwrap();
    assert_eq!(summary.session_kind.as_deref(), Some("worktree"));
    assert_eq!(summary.worktree_label.as_deref(), Some("fix-bug"));
}

#[tokio::test]
#[serial_test::serial]
async fn explicit_subagent_fork_kind_wins_over_worktree_target_cwd() {
    let home = TempDir::new().unwrap();
    let _env = xai_grok_test_support::EnvGuard::set("GROK_HOME", home.path());
    let adapter = JsonlStorageAdapter::with_root(home.path().join("sessions-root"));
    let source_info = Info {
        id: acp::SessionId::new("src-subagent-fork"),
        cwd: "/src".to_string(),
    };
    let target_info = Info {
        id: acp::SessionId::new("tgt-subagent-in-worktree"),
        cwd: worktree_target_cwd(home.path()),
    };
    adapter
        .init_session(&source_info, default_model_id())
        .await
        .unwrap();

    let options = CopySessionOptions {
        session_kind: Some("subagent_fork".to_string()),
        ..Default::default()
    };
    adapter
        .copy_session_data(&source_info, &target_info, options)
        .await
        .unwrap();

    let summary = adapter.load_summary(&target_info).await.unwrap();
    assert_eq!(summary.session_kind.as_deref(), Some("subagent_fork"));
    assert!(summary.source_workspace_dir.is_none());
    assert_eq!(summary.worktree_label.as_deref(), Some("fix-bug"));
}

async fn assert_copy_clears_pending_relocation(fork_filter: bool) {
    use crate::session::persistence::PendingCwdSwitchReminder;

    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source = Info {
        id: acp::SessionId::new(format!("pending-source-{fork_filter}")),
        cwd: "/src".into(),
    };
    let target = Info {
        id: acp::SessionId::new(format!("pending-target-{fork_filter}")),
        cwd: "/target".into(),
    };
    let mut summary = adapter
        .init_session(&source, default_model_id())
        .await
        .unwrap();
    summary.cwd_generation = 3;
    summary.previous_cwd = Some("/older".into());
    summary.pending_cwd_switch_reminder = Some(PendingCwdSwitchReminder {
        cwd_generation: 3,
        previous_cwd: "/src".into(),
        destination_cwd: "/destination".into(),
        content: "switch".into(),
        destination_project_instructions: None,
    });
    adapter.write_summary_sync(&source, &summary).unwrap();
    adapter
        .append_chat_message(
            &source,
            &ConversationItem::working_directory_switch("switch", 3),
        )
        .await
        .unwrap();

    adapter
        .copy_session_data(
            &source,
            &target,
            CopySessionOptions {
                fork_filter,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let copied = adapter.load_summary(&target).await.unwrap();
    assert_eq!(copied.cwd_generation, 3);
    assert_eq!(copied.previous_cwd.as_deref(), Some("/older"));
    assert!(copied.pending_cwd_switch_reminder.is_none());
    let expected_generation = if fork_filter { 0 } else { 3 };
    assert_eq!(
        copied.cwd_switch_bookkeeping_generation,
        expected_generation
    );
    if !fork_filter {
        let before = copied.num_chat_messages;
        assert!(matches!(
            adapter
                .append_cwd_switch_commit_aware(
                    &target,
                    &ConversationItem::working_directory_switch("switch", 3),
                )
                .await
                .unwrap(),
            xai_chat_state::StrictAppendAck::AlreadyPresent(item)
                if item.text_content() == "switch"
        ));
        let retried = adapter.load_summary(&target).await.unwrap();
        assert_eq!(retried.num_chat_messages, before);
        assert_eq!(
            SessionTranscriptReader::open(&adapter.session_dir(&target))
                .unwrap()
                .chat_history()
                .unwrap()
                .iter()
                .filter(|item| item.working_directory_switch_generation() == Some(3))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn unfiltered_copy_clears_pending_relocation() {
    assert_copy_clears_pending_relocation(false).await;
}

#[tokio::test]
async fn filtered_copy_clears_pending_relocation() {
    assert_copy_clears_pending_relocation(true).await;
}

/// Each sidecar flag gates exactly its own file: one fork per flag disables only that flag and asserts only its file is missing.
/// A transposed flag or path in the `copy_sidecar_file` call sites fails.
/// A defaults fork then proves all five copy with their contents intact.
#[tokio::test]
async fn sidecar_flags_gate_their_files_independently() {
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source = Info {
        id: acp::SessionId::new("src-sidecars"),
        cwd: "/src".to_string(),
    };
    adapter
        .init_session(&source, default_model_id())
        .await
        .unwrap();
    std::fs::write(adapter.plan_file(&source), b"plan").unwrap();
    std::fs::write(adapter.signals_file(&source), b"signals").unwrap();
    std::fs::write(adapter.plan_mode_state_file(&source), b"plan-mode").unwrap();
    std::fs::write(
        adapter.session_dir(&source).join("tool_state.json"),
        b"{\"todo\":[]}",
    )
    .unwrap();
    write_announcement(&adapter, &source, b"announcements".to_vec());

    type DisableFlag = fn(&mut CopySessionOptions);
    let cases: [(&str, DisableFlag); 5] = [
        ("plan", |o| o.copy_plan_state = false),
        ("signals", |o| o.copy_signals = false),
        ("plan_mode", |o| o.copy_plan_mode_state = false),
        ("tool_state", |o| o.copy_tool_state = false),
        ("announcement", |o| o.copy_announcement_state = false),
    ];
    for (off, (name, disable)) in cases.iter().enumerate() {
        let target = Info {
            id: acp::SessionId::new(format!("tgt-sidecar-off-{name}")),
            cwd: "/tgt".to_string(),
        };
        let mut options = CopySessionOptions::default();
        disable(&mut options);
        let result = adapter
            .copy_session_data(&source, &target, options)
            .await
            .unwrap();
        let copied = [
            result.plan_state_copied,
            result.signals_copied,
            result.plan_mode_state_copied,
            result.tool_state_copied,
            result.announcement_state_copied,
        ];
        let view = SessionTranscriptReader::open(&adapter.session_dir(&target)).unwrap();
        let present = [
            "plan.json",
            "signals.json",
            "plan_mode.json",
            "tool_state.json",
            "announcement_state.json",
        ]
        .map(|name| view.bytes(name).is_some());
        for (i, (copied, present)) in copied.into_iter().zip(present).enumerate() {
            let expected = i != off;
            assert_eq!(copied, expected, "{name} off: sidecar {i} copied flag");
            assert_eq!(present, expected, "{name} off: sidecar {i} file present");
        }
    }

    let target_on = Info {
        id: acp::SessionId::new("tgt-sidecars-on"),
        cwd: "/tgt".to_string(),
    };
    let result = adapter
        .copy_session_data(&source, &target_on, CopySessionOptions::default())
        .await
        .unwrap();
    assert!(result.plan_state_copied);
    assert!(result.signals_copied);
    assert!(result.plan_mode_state_copied);
    assert!(result.tool_state_copied);
    assert!(result.announcement_state_copied);
    assert_eq!(
        std::fs::read(adapter.plan_file(&target_on)).unwrap(),
        b"plan"
    );
    assert_eq!(
        std::fs::read(adapter.signals_file(&target_on)).unwrap(),
        b"signals"
    );
    assert_eq!(
        std::fs::read(adapter.plan_mode_state_file(&target_on)).unwrap(),
        b"plan-mode"
    );
    assert_eq!(
        std::fs::read(adapter.session_dir(&target_on).join("tool_state.json")).unwrap(),
        b"{\"todo\":[]}"
    );
    assert_eq!(
        SessionTranscriptReader::open(&adapter.session_dir(&target_on))
            .unwrap()
            .bytes("announcement_state.json")
            .unwrap(),
        b"announcements"
    );
}

#[tokio::test]
async fn fork_restamps_usage_session_id() {
    use crate::session::usage_file::SessionUsageFile;

    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source = Info {
        id: acp::SessionId::new("src-usage"),
        cwd: "/src".to_string(),
    };
    adapter
        .init_session(&source, default_model_id())
        .await
        .unwrap();

    let mut usage = SessionUsageFile::new(source.id.to_string());
    usage.apply_turn(
        1,
        "t1",
        &crate::session::usage_file::UsageSummary {
            input_tokens: 10,
            output_tokens: 2,
            total_tokens: 12,
            model_calls: 1,
            turn_count: 1,
            ..Default::default()
        },
        None,
    );
    adapter.write_usage(&source, &usage).await.unwrap();

    let target = Info {
        id: acp::SessionId::new("tgt-usage"),
        cwd: "/tgt".to_string(),
    };
    adapter
        .copy_session_data(&source, &target, CopySessionOptions::default())
        .await
        .unwrap();

    let copied = adapter.read_usage(&target).await.unwrap().unwrap();
    assert_eq!(copied.session_id, "tgt-usage");
    assert_eq!(copied.turns.len(), 1);
    assert_eq!(copied.session.input_tokens, 10);
}

#[tokio::test]
async fn truncating_fork_drops_later_usage_turns() {
    use crate::session::usage_file::SessionUsageFile;

    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source = Info {
        id: acp::SessionId::new("src-usage-trunc"),
        cwd: "/src".to_string(),
    };
    adapter
        .init_session(&source, default_model_id())
        .await
        .unwrap();

    let mut usage = SessionUsageFile::new(source.id.to_string());
    let first = crate::session::usage_file::UsageSummary {
        input_tokens: 10,
        output_tokens: 2,
        total_tokens: 12,
        model_calls: 1,
        turn_count: 1,
        ..Default::default()
    };
    usage.apply_turn(1, "t1", &first, None);
    usage.apply_turn(
        2,
        "t2",
        &crate::session::usage_file::UsageSummary {
            input_tokens: 25,
            output_tokens: 7,
            total_tokens: 32,
            model_calls: 2,
            ..Default::default()
        },
        Some(&first),
    );
    adapter.write_usage(&source, &usage).await.unwrap();
    adapter
        .write_signals(
            &source,
            &crate::session::signals::SessionSignals {
                turn_count: 5,
                user_message_count: 5,
                assistant_message_count: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let target = Info {
        id: acp::SessionId::new("tgt-usage-trunc"),
        cwd: "/tgt".to_string(),
    };
    adapter
        .copy_session_data(
            &source,
            &target,
            CopySessionOptions {
                target_prompt_index: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let copied = adapter.read_usage(&target).await.unwrap().unwrap();
    assert_eq!(copied.session_id, "tgt-usage-trunc");
    assert_eq!(copied.turns.len(), 1);
    assert_eq!(copied.turns.first().map(|t| t.turn_number), Some(1));
    assert_eq!(copied.session.input_tokens, 10);
    let signals = adapter
        .load_session(&target)
        .await
        .unwrap()
        .signals
        .unwrap();
    assert_eq!(signals.turn_count, 1);
    assert_eq!(signals.user_message_count, 1);
}

#[tokio::test]
async fn copy_usage_is_independent_of_copy_signals() {
    use crate::session::usage_file::SessionUsageFile;

    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source = Info {
        id: acp::SessionId::new("src-usage-flag"),
        cwd: "/src".to_string(),
    };
    adapter
        .init_session(&source, default_model_id())
        .await
        .unwrap();
    std::fs::write(adapter.signals_file(&source), b"signals").unwrap();
    let mut usage = SessionUsageFile::new(source.id.to_string());
    usage.apply_turn(
        1,
        "t1",
        &crate::session::usage_file::UsageSummary {
            input_tokens: 10,
            total_tokens: 10,
            model_calls: 1,
            turn_count: 1,
            ..Default::default()
        },
        None,
    );
    adapter.write_usage(&source, &usage).await.unwrap();

    let no_signals = Info {
        id: acp::SessionId::new("tgt-no-signals"),
        cwd: "/tgt".to_string(),
    };
    adapter
        .copy_session_data(
            &source,
            &no_signals,
            CopySessionOptions {
                copy_signals: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let seeded = adapter
        .load_session(&no_signals)
        .await
        .unwrap()
        .signals
        .unwrap();
    assert_eq!(seeded.turn_count, 1);
    assert!(adapter.read_usage(&no_signals).await.unwrap().is_some());

    let no_usage = Info {
        id: acp::SessionId::new("tgt-no-usage"),
        cwd: "/tgt".to_string(),
    };
    adapter
        .copy_session_data(
            &source,
            &no_usage,
            CopySessionOptions {
                copy_usage: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(adapter.signals_file(&no_usage).exists());
    assert!(adapter.read_usage(&no_usage).await.unwrap().is_none());
}

/// The copied announcement state must end those episodes or a still-down server is never re-announced to the child.
/// The fixture and assertions use the real [`AnnouncementState`] so the strip helper's hard-coded key cannot drift from the serde name unnoticed.
/// On a rename the helper would no-op and the typed emptiness assert below would fail.
#[tokio::test]
async fn fork_truncation_clears_announced_failure_episodes() {
    use crate::session::announcement_state::{
        AnnouncedFailure, AnnouncementState, McpServerFingerprint,
    };

    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source = Info {
        id: acp::SessionId::new("src-episodes"),
        cwd: "/src".to_string(),
    };
    adapter
        .init_session(&source, default_model_id())
        .await
        .unwrap();
    let mut state = serde_json::to_value(AnnouncementState {
        mcp_server_fingerprints: std::collections::HashMap::from([(
            "srv".to_string(),
            McpServerFingerprint {
                tool_count: 1,
                description_hash: 2,
                tool_names_hash: 3,
            },
        )]),
        announced_skill_names: std::collections::HashSet::from(["commit".to_string()]),
        announced_failed_servers: std::collections::HashMap::from([(
            "dead".to_string(),
            AnnouncedFailure::Transport,
        )]),
    })
    .unwrap();
    state
        .as_object_mut()
        .unwrap()
        .insert("some_future_field".to_string(), true.into());
    write_announcement(&adapter, &source, serde_json::to_vec(&state).unwrap());

    type SetOption = fn(&mut CopySessionOptions);
    let cases: [(&str, SetOption); 2] = [
        ("truncating", |o| o.target_prompt_index = Some(0)),
        ("filtering", |o| o.fork_filter = true),
    ];
    for (name, set) in cases {
        let target = Info {
            id: acp::SessionId::new(format!("tgt-episodes-{name}")),
            cwd: "/tgt".to_string(),
        };
        let mut options = CopySessionOptions::default();
        set(&mut options);
        adapter
            .copy_session_data(&source, &target, options)
            .await
            .unwrap();
        let raw = SessionTranscriptReader::open(&adapter.session_dir(&target))
            .unwrap()
            .bytes("announcement_state.json")
            .unwrap()
            .to_vec();
        let copied: AnnouncementState = serde_json::from_slice(&raw).unwrap();
        assert!(
            copied.announced_failed_servers.is_empty(),
            "{name}: failure episodes must be cleared"
        );
        assert_eq!(
            copied
                .mcp_server_fingerprints
                .get("srv")
                .map(|s| s.tool_count),
            Some(1),
            "{name}: fingerprints survive"
        );
        assert!(
            copied.announced_skill_names.contains("commit"),
            "{name}: skill names survive"
        );
        let raw: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            raw.get("some_future_field"),
            Some(&serde_json::Value::Bool(true)),
            "{name}: unknown fields survive"
        );
    }

    let target_full = Info {
        id: acp::SessionId::new("tgt-episodes-full"),
        cwd: "/tgt".to_string(),
    };
    adapter
        .copy_session_data(&source, &target_full, CopySessionOptions::default())
        .await
        .unwrap();
    let copied: AnnouncementState = serde_json::from_slice(
        SessionTranscriptReader::open(&adapter.session_dir(&target_full))
            .unwrap()
            .bytes("announcement_state.json")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        copied.announced_failed_servers.get("dead"),
        Some(&AnnouncedFailure::Transport),
        "full fork keeps episodes: its context retains the announcement"
    );
}

/// An overlong line is discarded without consuming an index, so the two copy passes stay aligned.
#[test]
fn capped_line_reader_discards_overlong_lines_without_shifting_indexes() {
    fn collect(input: &[u8], cap: usize) -> Vec<(usize, Vec<u8>)> {
        let mut seen = Vec::new();
        super::for_each_jsonl_line_capped(std::io::Cursor::new(input), cap, |index, line| {
            seen.push((index, line.to_vec()));
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap();
        seen
    }

    // Exactly cap content bytes: kept.
    assert_eq!(collect(b"abcd\n", 4), vec![(0, b"abcd".to_vec())]);
    // One over cap: discarded; the next line takes the next index, not a shifted one
    assert_eq!(
        collect(b"aa\nxxxxx\nbb\n", 4),
        vec![(0, b"aa".to_vec()), (1, b"bb".to_vec())]
    );
    // Overlong spanning several drain chunks still finds the line end.
    assert_eq!(
        collect(b"xxxxxxxxxxxxxxxxxxxxx\ncc\n", 4),
        vec![(0, b"cc".to_vec())]
    );
    // Overlong unterminated at EOF: drain hits EOF and stops cleanly.
    assert_eq!(collect(b"aa\nxxxxxxxx", 4), vec![(0, b"aa".to_vec())]);
    // Unterminated within-cap tail is kept, matching the uncapped reader.
    assert_eq!(
        collect(b"aa\nbb", 4),
        vec![(0, b"aa".to_vec()), (1, b"bb".to_vec())]
    );
}

fn write_announcement(adapter: &JsonlStorageAdapter, info: &Info, bytes: Vec<u8>) {
    use crate::session::storage::journal_v2::Journal;
    use xai_grok_session_kernel::frame::FactKind;
    Journal::acquire(&adapter.session_dir(info))
        .unwrap()
        .lock()
        .unwrap()
        .write(FactKind::Announcement, bytes)
        .unwrap();
}
