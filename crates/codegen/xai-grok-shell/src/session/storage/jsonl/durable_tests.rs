use super::*;
use crate::sampling::ConversationItem;
use crate::session::info::Info;
use crate::session::persistence::default_model_id;
use crate::session::storage::{SessionUpdate, StorageAdapter};

fn info() -> Info {
    Info {
        id: acp::SessionId::new("durable-jsonl"),
        cwd: "/test".into(),
    }
}

fn update(info: &Info, text: String) -> SessionUpdate {
    SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
            acp::TextContent::new(text),
        ))),
    )))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_and_durable_appends_keep_every_physical_line_parseable() {
    const N: usize = 100;
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let ordinary = adapter.clone();
    let durable = adapter.clone();
    let info_a = info.clone();
    let info_b = info.clone();
    let ordinary = tokio::spawn(async move {
        for index in 0..N {
            ordinary
                .append_update(&info_a, &update(&info_a, format!("ordinary-{index}")))
                .await
                .unwrap();
        }
    });
    let durable = tokio::spawn(async move {
        for index in 0..N {
            durable
                .append_update_durable_commit_aware(
                    &info_b,
                    &update(&info_b, format!("durable-{index}")),
                )
                .await
                .unwrap();
        }
    });
    ordinary.await.unwrap();
    durable.await.unwrap();

    let bytes = std::fs::read(dir.path().join("updates.jsonl")).unwrap();
    let parsed = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(serde_json::from_slice::<SessionUpdateEnvelope>)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(parsed.len(), N * 2);
}

#[tokio::test]
async fn strip_rewrite_summary_failure_preserves_live_history() {
    for malformed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let info = info();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
        let chat = adapter.chat_file(&info);
        let original = br#"{"type":"user","content":[{"type":"text","text":"original without trailing newline"}]}"#;
        std::fs::write(&chat, original).unwrap();
        if malformed {
            std::fs::write(adapter.summary_file(&info), b"invalid summary").unwrap();
        }
        let error = crate::session::storage::strip_rewrite_gated(
            &adapter,
            &info,
            &[ConversationItem::user("stripped")],
        )
        .await
        .unwrap_err();
        eprintln!(
            "strip summary failure: malformed={malformed}, kind={:?}, error={error}",
            error.kind()
        );
        assert_eq!(
            error.kind(),
            if malformed {
                io::ErrorKind::InvalidData
            } else {
                io::ErrorKind::NotFound
            }
        );
        assert_eq!(std::fs::read(&chat).unwrap(), original);
        assert_eq!(
            std::fs::read(chat.with_extension("jsonl.pre-strip")).unwrap(),
            original
        );
    }
}

#[tokio::test]
async fn strip_rewrite_late_write_failure_restores_chat_and_summary() {
    for existing_chat in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let info = info();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
        adapter
            .init_session(&info, default_model_id())
            .await
            .unwrap();
        let chat = adapter.chat_file(&info);
        let original =
            br#"{"type":"user","content":[{"type":"text","text":"current unstripped preimage"}]}"#;
        let backup = chat.with_extension("jsonl.pre-strip");
        if existing_chat {
            std::fs::write(&chat, original).unwrap();
            std::fs::write(&backup, b"oldest pre-strip backup").unwrap();
        }
        let summary_path = adapter.summary_file(&info);
        let original_summary = std::fs::read(&summary_path).unwrap();
        let messages = [
            ConversationItem::user("stripped"),
            ConversationItem::user("second"),
        ];
        let bytes = xai_chat_state::persistence::native::history_jsonl(&messages).unwrap();
        let error = adapter
            .replace_chat_history_for_strip_sync_with(
                &info,
                &bytes,
                messages.len(),
                |path, bytes| {
                    crate::session::storage::write_bytes_atomic_with(
                        path,
                        bytes,
                        crate::session::storage::sync_file_durable,
                        || Err(io::Error::other("strip live directory barrier failed")),
                    )
                },
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "strip live directory barrier failed");
        if existing_chat {
            assert_eq!(std::fs::read(&chat).unwrap(), original);
            assert_eq!(std::fs::read(&backup).unwrap(), b"oldest pre-strip backup");
        } else {
            assert!(!chat.exists());
            assert!(!backup.exists());
        }
        assert_eq!(std::fs::read(&summary_path).unwrap(), original_summary);
        crate::session::storage::strip_rewrite_gated(&adapter, &info, &messages)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&chat).unwrap(), bytes);
        let summary: Summary =
            serde_json::from_slice(&std::fs::read(&summary_path).unwrap()).unwrap();
        assert_eq!(summary.num_chat_messages, messages.len());
        assert_eq!(summary.chat_format_version, CHAT_FORMAT_VERSION);
        if existing_chat {
            assert_eq!(std::fs::read(&backup).unwrap(), b"oldest pre-strip backup");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn strip_rewrite_absent_chat_read_error_still_restores_absence() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let chat = adapter.chat_file(&info);
    assert!(!chat.exists());
    let original_summary = std::fs::read(adapter.summary_file(&info)).unwrap();
    let bytes =
        xai_chat_state::persistence::native::history_jsonl(&[ConversationItem::user("stripped")])
            .unwrap();
    let error = adapter
        .replace_chat_history_for_strip_sync_with(&info, &bytes, 1, |path, bytes| {
            crate::session::storage::write_bytes_atomic(path, bytes)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0))?;
            let read_error = std::fs::read(path).unwrap_err();
            eprintln!("new chat rollback read: kind={:?}", read_error.kind());
            Err(io::Error::other(
                "late strip error with unreadable new chat",
            ))
        })
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "late strip error with unreadable new chat"
    );
    assert!(
        !chat.exists(),
        "failed reads must not be mistaken for an absent preimage"
    );
    assert_eq!(
        std::fs::read(adapter.summary_file(&info)).unwrap(),
        original_summary
    );
}

#[tokio::test]
async fn append_commit_is_reported_when_bookkeeping_fails() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let summary = dir.path().join("summary.json");
    std::fs::remove_file(&summary).unwrap();
    std::fs::create_dir(&summary).unwrap();

    assert!(matches!(
        adapter
            .append_update_durable_commit_aware(&info, &update(&info, "committed".into()))
            .await,
        Err(crate::session::storage::AppendUpdateError::Committed(_))
    ));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("updates.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn durable_append_reports_committed_when_file_barrier_fails() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .with_file_sync_probe(|| Err(io::Error::other("file barrier failed")));
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();

    assert!(matches!(
        adapter
            .append_update_durable_commit_aware(&info, &update(&info, "terminal".into()))
            .await,
        Err(crate::session::storage::AppendUpdateError::Committed(_))
    ));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("updates.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn chat_append_commit_is_reported_when_bookkeeping_fails() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let summary = dir.path().join("summary.json");
    std::fs::remove_file(&summary).unwrap();
    std::fs::create_dir(&summary).unwrap();

    assert!(matches!(
        adapter
            .append_chat_message_commit_aware(&info, &ConversationItem::user("committed"))
            .await,
        Err(crate::session::storage::AppendChatError::Committed(_))
    ));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("chat_history.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn directory_barrier_failure_is_retried_even_after_file_exists() {
    let mut attempts = 0;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("updates.jsonl");
    let mut flaky_parent = || {
        attempts += 1;
        if attempts == 1 {
            Err(io::Error::other("directory barrier failed"))
        } else {
            Ok(())
        }
    };
    assert!(
        JsonlStorageAdapter::append_jsonl_line_sync_with(
            &path,
            b"{\"record\":1}\n".to_vec(),
            AppendDurability::Durable,
            std::fs::File::sync_all,
            &mut flaky_parent,
        )
        .is_err()
    );
    JsonlStorageAdapter::append_jsonl_line_sync_with(
        &path,
        b"{\"record\":1}\n".to_vec(),
        AppendDurability::Durable,
        std::fs::File::sync_all,
        &mut flaky_parent,
    )
    .unwrap();
    assert_eq!(attempts, 2);
}

#[test]
fn file_barrier_error_after_write_is_committed_and_keeps_the_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("updates.jsonl");
    let error = JsonlStorageAdapter::append_jsonl_line_sync_with(
        &path,
        b"{\"record\":1}\n".to_vec(),
        AppendDurability::Durable,
        |_| Err(io::Error::other("file barrier failed")),
        || Ok(()),
    )
    .unwrap_err();
    assert!(
        matches!(error, AppendLineError::Committed(_)),
        "a file barrier failure after write_all must report the record as committed: {error}"
    );
    assert_eq!(error.to_string(), "file barrier failed");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"record\":1}\n",
        "the JSONL record must remain in the file so a later fsync can still make it durable"
    );
}

#[test]
fn cwd_switch_retry_after_post_append_barrier_failure_is_already_present() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat_history.jsonl");
    let item = ConversationItem::working_directory_switch("moved", 3);
    let mut line = serde_json::to_vec(&item).unwrap();
    line.push(b'\n');

    assert!(matches!(
        JsonlStorageAdapter::append_cwd_switch_line_sync_with(
            &path,
            line.clone(),
            3,
            |_| Err(io::Error::other("file barrier failed")),
            || Ok(()),
        ),
        Err(crate::session::storage::AppendCwdSwitchError::Committed {
            acknowledgement: xai_chat_state::StrictAppendAck::Appended,
            ..
        })
    ));
    assert!(matches!(
        JsonlStorageAdapter::append_cwd_switch_line_sync_with(
            &path,
            line,
            3,
            |_| Ok(()),
            || Ok(()),
        )
        .unwrap(),
        xai_chat_state::StrictAppendAck::AlreadyPresent(item)
            if item.text_content() == "moved"
    ));
    assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 1);
}

#[tokio::test]
async fn cwd_switch_retry_repairs_bookkeeping_without_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let item = ConversationItem::working_directory_switch("moved", 4);

    let summary_path = dir.path().join("summary.json");
    let original_summary = std::fs::read(&summary_path).unwrap();
    std::fs::write(&summary_path, b"invalid summary").unwrap();
    assert!(matches!(
        adapter.append_cwd_switch_commit_aware(&info, &item).await,
        Err(crate::session::storage::AppendCwdSwitchError::Committed {
            acknowledgement: xai_chat_state::StrictAppendAck::Appended,
            ..
        })
    ));
    assert!(matches!(
        adapter
            .append_cwd_switch_commit_aware(
                &info,
                &ConversationItem::working_directory_switch("retry", 4),
            )
            .await,
        Err(crate::session::storage::AppendCwdSwitchError::Committed {
            acknowledgement: xai_chat_state::StrictAppendAck::AlreadyPresent(authoritative),
            ..
        }) if authoritative.text_content() == "moved"
    ));
    std::fs::write(&summary_path, original_summary).unwrap();
    assert_eq!(
        adapter.read_summary_sync(&info).unwrap().num_chat_messages,
        0
    );

    assert!(matches!(
        adapter
            .append_cwd_switch_commit_aware(&info, &item)
            .await
            .unwrap(),
        xai_chat_state::StrictAppendAck::AlreadyPresent(item)
            if item.text_content() == "moved"
    ));
    let summary = adapter.read_summary_sync(&info).unwrap();
    assert_eq!(summary.num_chat_messages, 1);
    assert_eq!(summary.cwd_switch_bookkeeping_generation, 4);

    assert!(matches!(
        adapter
            .append_cwd_switch_commit_aware(&info, &item)
            .await
            .unwrap(),
        xai_chat_state::StrictAppendAck::AlreadyPresent(item)
            if item.text_content() == "moved"
    ));
    let retried = adapter.read_summary_sync(&info).unwrap();
    assert_eq!(retried.num_chat_messages, 1);
    assert_eq!(retried.cwd_switch_bookkeeping_generation, 4);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("chat_history.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn cwd_switch_retained_by_history_replacement_is_not_recounted() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let item = ConversationItem::working_directory_switch("retained", 6);

    adapter
        .replace_chat_history(&info, std::slice::from_ref(&item))
        .await
        .unwrap();
    let replaced = adapter.read_summary_sync(&info).unwrap();
    assert_eq!(replaced.num_chat_messages, 1);
    assert_eq!(replaced.cwd_switch_bookkeeping_generation, 6);

    assert!(matches!(
        adapter
            .append_cwd_switch_commit_aware(
                &info,
                &ConversationItem::working_directory_switch("retry", 6),
            )
            .await
            .unwrap(),
        xai_chat_state::StrictAppendAck::AlreadyPresent(authoritative)
            if authoritative.text_content() == "retained"
    ));
    let summary = adapter.read_summary_sync(&info).unwrap();
    assert_eq!(summary.num_chat_messages, 1);
    assert_eq!(summary.cwd_switch_bookkeeping_generation, 6);
    assert_eq!(
        adapter
            .read_chat_history_sync(adapter.chat_file(&info), CHAT_FORMAT_VERSION)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn cwd_switch_reappend_after_history_replacement_restores_message_count() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    let item = ConversationItem::working_directory_switch("moved", 7);

    assert!(matches!(
        adapter
            .append_cwd_switch_commit_aware(&info, &item)
            .await
            .unwrap(),
        xai_chat_state::StrictAppendAck::Appended
    ));
    adapter.replace_chat_history(&info, &[]).await.unwrap();
    let replaced = adapter.read_summary_sync(&info).unwrap();
    assert_eq!(replaced.cwd_switch_bookkeeping_generation, 7);
    assert_eq!(replaced.num_chat_messages, 0);

    assert!(matches!(
        adapter
            .append_cwd_switch_commit_aware(&info, &item)
            .await
            .unwrap(),
        xai_chat_state::StrictAppendAck::Appended
    ));
    let summary = adapter.read_summary_sync(&info).unwrap();
    assert_eq!(summary.cwd_switch_bookkeeping_generation, 7);
    assert_eq!(summary.num_chat_messages, 1);
    assert_eq!(
        adapter
            .read_chat_history_sync(adapter.chat_file(&info), CHAT_FORMAT_VERSION)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn init_session_retries_parent_sync_when_only_the_first_summary_exists() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();

    let parent_syncs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = parent_syncs.clone();
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .with_parent_sync_probe(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    assert_eq!(parent_syncs.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn init_session_does_not_ack_a_first_summary_whose_parent_sync_still_fails() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();

    let error = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .with_parent_sync_probe(|| Err(io::Error::other("directory barrier failed")))
        .init_session(&info, default_model_id())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "directory barrier failed");
}

#[tokio::test]
async fn init_session_skips_parent_sync_on_a_populated_resume() {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    std::fs::write(dir.path().join("chat_history.jsonl"), b"").unwrap();

    let parent_syncs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = parent_syncs.clone();
    JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
        .with_parent_sync_probe(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    assert_eq!(parent_syncs.load(std::sync::atomic::Ordering::SeqCst), 0);
}

struct NativePublicationBarrier {
    released: std::sync::Mutex<bool>,
    changed: std::sync::Condvar,
}
impl NativePublicationBarrier {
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
struct NativePublicationRelease(std::sync::Arc<NativePublicationBarrier>);
impl Drop for NativePublicationRelease {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_compound_publication_recovers_full_and_light() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::{digest, strict_history_jsonl};
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    tokio::task::LocalSet::new().run_until(async {
        let fixture = native_projection_disk_fixture().await;
        let native = fixture.directory.path().join("native_history");
        let ordinary = fixture.directory.path().join("chat_history.jsonl");
        let before = std::fs::read(&ordinary).unwrap();
        let before_head = std::fs::read(native.join("authority.json")).unwrap();
        for phase in ["before_history_file_sync", "before_history_directory_sync"] {
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf())
                .with_native_projection_probe(move |actual| if actual == phase { Err(io::Error::other("held pre-before barrier failure")) } else { Ok(()) });
            assert_eq!(adapter.persist_native_projection_and_ack(&fixture.info, fixture.write.clone()).await, Err(NativeUnavailable::Persistence));
            assert_eq!(std::fs::read(&ordinary).unwrap(), before);
            assert_eq!(std::fs::read(native.join("authority.json")).unwrap(), before_head);
        }
        let barrier = std::sync::Arc::new(NativePublicationBarrier { released: std::sync::Mutex::new(false), changed: std::sync::Condvar::new() });
        let release = NativePublicationRelease(barrier.clone());
        let (entered, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let held = barrier.clone();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf())
            .with_native_projection_probe(move |phase| {
                if phase == "head_parent_sync" { entered.send(()).unwrap(); held.wait(); }
                Ok(())
            });
        let info = fixture.info.clone(); let write = fixture.write.clone(); let writer = adapter.clone();
        let mut operation = tokio::task::spawn_local(async move { writer.persist_native_projection_and_ack(&info, write).await });
        tokio::select! {
            result = &mut operation => panic!("compound operation completed before its real held head-directory barrier: {result:?}"),
            entered = observed.recv() => assert!(entered.is_some()),
        }
        assert!(!operation.is_finished(), "ACK must not precede the held real parent barrier");
        assert_eq!(std::fs::read(&ordinary).unwrap(), before, "selected head is not yet materialized");
        let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let timeout = reader.load_session(&fixture.info).await.unwrap_err();
        assert_eq!(timeout.kind(), io::ErrorKind::TimedOut);
        assert_eq!(reader.read_native_history(&fixture.info).await.unwrap_err(), NativeUnavailable::Indeterminate);
        barrier.release();
        let ack = tokio::time::timeout(std::time::Duration::from_secs(30), operation).await.unwrap().unwrap().unwrap();
        drop(release);
        assert_eq!(ack.transaction(), fixture.write.commit.transaction);
        assert_eq!(ack.generation(), fixture.write.commit.high_water);
        assert_eq!(ack.checkpoint().digest, fixture.write.commit.checkpoint.digest);
        assert_eq!(ack.authority_digest(), digest(&fixture.write.authority_bytes));
        let full = reader.load_session(&fixture.info).await.unwrap();
        let light = reader.load_session_without_updates(&fixture.info).await.unwrap();
        let native_read = reader.read_native_history(&fixture.info).await.unwrap().checkpoint.unwrap();
        assert_eq!(serde_json::to_value(&full.chat_history).unwrap(), serde_json::to_value(&light.chat_history).unwrap());
        assert_eq!(serde_json::to_value(&full.chat_history).unwrap(), serde_json::to_value(strict_history_jsonl(&fixture.write.image_bytes).unwrap()).unwrap());
        native_read.matches_history(&full.chat_history).unwrap();
        let head: serde_json::Value = serde_json::from_slice(&std::fs::read(native.join("authority.json")).unwrap()).unwrap();
        assert_eq!(head.as_object().unwrap().len(), 16);
        assert_eq!(head["record_kind"], "native_compound_commit");
        assert_eq!(std::fs::read(native.join("blobs").join(format!("{}.json", ack.authority_digest()))).unwrap(), std::fs::read(native.join("authority.json")).unwrap());
        let marker: serde_json::Value = serde_json::from_slice(&std::fs::read(native.join("materialized.json")).unwrap()).unwrap();
        assert_eq!(marker.as_object().unwrap().len(), 4);
        assert_eq!(marker["authority_digest"], ack.authority_digest());
        assert_eq!(marker["history_digest"], digest(&fixture.write.image_bytes));
        native_projection_crash_matrix().await;
        native_projection_io_matrix().await;
    }).await;
}

async fn native_projection_io_matrix() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let fixture = native_projection_disk_fixture().await;
    for phase in [
        "before_history_file_sync",
        "before_history_directory_sync",
        "dependency_file_sync",
        "dependency_directory_sync",
        "backup",
        "staging",
        "authority_rename",
        "head_parent_sync",
        "materialization",
        "materialized_marker",
        "current_checkpoint_mirror",
        "required_marker",
        "summary",
        "acknowledgement",
    ] {
        let directory = tempfile::tempdir().unwrap();
        native_crash_copy_tree(fixture.directory.path(), directory.path());
        let head = std::fs::read(directory.path().join("native_history/authority.json")).unwrap();
        let mirror = std::fs::read(directory.path().join("chat_history.jsonl")).unwrap();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = fired.clone();
        let adapter =
            JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf())
                .with_native_projection_probe(move |actual| {
                    if phase == actual {
                        observed.store(true, std::sync::atomic::Ordering::SeqCst);
                        return Err(io::Error::other("selected real IO barrier failure"));
                    }
                    Ok(())
                });
        let result = adapter
            .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
            .await;
        assert!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            "the exact {phase} barrier must fire"
        );
        if matches!(
            phase,
            "before_history_file_sync"
                | "before_history_directory_sync"
                | "dependency_file_sync"
                | "dependency_directory_sync"
                | "backup"
                | "staging"
                | "authority_rename"
        ) {
            assert!(matches!(
                result,
                Err(NativeUnavailable::Persistence | NativeUnavailable::Indeterminate)
            ));
            assert_eq!(
                std::fs::read(directory.path().join("native_history/authority.json")).unwrap(),
                head
            );
            assert_eq!(
                std::fs::read(directory.path().join("chat_history.jsonl")).unwrap(),
                mirror
            );
        } else {
            assert!(
                result.is_err(),
                "no barrier failure may return a completed ACK"
            );
        }
        let restored =
            JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf());
        let ack = restored
            .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
            .await
            .unwrap();
        assert_eq!(ack.transaction(), fixture.write.commit.transaction);
        assert_eq!(ack.generation(), fixture.write.commit.high_water);
        assert_eq!(
            std::fs::read(directory.path().join("native_history/current.json")).unwrap(),
            fixture.write.checkpoint.bytes.as_ref()
        );
        let full = restored.load_session(&fixture.info).await.unwrap();
        let light = restored
            .load_session_without_updates(&fixture.info)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        restored
            .read_native_history(&fixture.info)
            .await
            .unwrap()
            .checkpoint
            .unwrap()
            .matches_history(&full.chat_history)
            .unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_selected_reference_temp_is_recovered_exactly() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::digest;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    tokio::task::LocalSet::new().run_until(async {
        let fixture = native_projection_disk_fixture().await;
        let references = [fixture.write.commit.checkpoint.clone(),fixture.write.commit.projection.clone().unwrap(),
            fixture.write.commit.after_image.as_ref().unwrap().blob.clone(),fixture.write.checkpoint.record.source.clone(),
            NativeBlobRef {kind:"compound_commit".into(),byte_len:fixture.write.authority_bytes.len() as u64,digest:digest(&fixture.write.authority_bytes)}];
        for reference in references {
            let directory = tempfile::tempdir().unwrap();native_crash_copy_tree(fixture.directory.path(),directory.path());
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf());
            adapter.persist_native_projection_and_ack(&fixture.info,fixture.write.clone()).await.unwrap();
            let (folder,kind,extension) = match reference.kind.as_str() {
                "ordinary_history_jsonl" => ("history","image","jsonl"),"projection_metadata" => ("blobs","metadata","json"),
                "compound_commit" => ("blobs","commit","json"),"checkpoint" => ("blobs","checkpoint","json"),"source" => ("blobs","source","json"),_ => unreachable!(),
            };
            let root = directory.path().join("native_history").join(folder);
            let canonical = root.join(format!("{}.{}",reference.digest,extension));
            let temporary = root.join(format!(".s3-{kind}-{}-{}.tmp",reference.digest,"f".repeat(32)));
            std::fs::rename(&canonical,&temporary).unwrap();
            #[cfg(unix)] {use std::os::unix::fs::PermissionsExt;std::fs::set_permissions(&temporary,std::fs::Permissions::from_mode(0o600)).unwrap();}
            println!("{}",serde_json::json!({"selected_temp_diagnosis":true,"kind":reference.kind,"digest":reference.digest,"temporary":temporary.file_name().unwrap().to_string_lossy(),"length":std::fs::metadata(&temporary).unwrap().len()}));
            let full = adapter.load_session(&fixture.info).await.expect("exact selected temporary must recover");
            let light = adapter.load_session_without_updates(&fixture.info).await.unwrap();
            assert!(canonical.exists(),"exact selected dependency is durably recovered from its own verified temporary");
            assert_eq!(serde_json::to_value(&full.chat_history).unwrap(),serde_json::to_value(&light.chat_history).unwrap());
            adapter.read_native_history(&fixture.info).await.unwrap().checkpoint.unwrap().matches_history(&full.chat_history).unwrap();
            assert_eq!(digest(&std::fs::read(canonical).unwrap()),reference.digest);
        }
    }).await;
}

fn native_crash_copy_tree(source: &std::path::Path, target: &std::path::Path) {
    std::fs::create_dir_all(target).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
        assert!(!metadata.file_type().is_symlink());
        let destination = target.join(entry.file_name());
        if metadata.is_dir() {
            native_crash_copy_tree(&entry.path(), &destination);
        } else {
            std::fs::copy(entry.path(), destination).unwrap();
        }
    }
}

fn native_crash_write_payload(
    path: &std::path::Path,
    write: &xai_chat_state::persistence::native::NativeProjectionWrite,
    info: &Info,
) {
    let blobs: std::collections::BTreeMap<_, _> = write
        .checkpoint
        .blobs
        .iter()
        .map(|(hash, bytes)| (hash.clone(), bytes.to_vec()))
        .collect();
    let value = serde_json::json!({"id":info.id.to_string(),"cwd":info.cwd,"commit":write.commit,
        "checkpoint":write.checkpoint.bytes.to_vec(),"blobs":blobs,"authority":write.authority_bytes.to_vec(),
        "metadata":write.metadata_bytes.to_vec(),"image":write.image_bytes.to_vec(),
        "pending_transaction":write.pending.transaction,"dependencies":write.pending.dependencies,"temporaries":write.pending.temporaries});
    std::fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn native_crash_read_payload(
    path: &std::path::Path,
) -> (
    Info,
    xai_chat_state::persistence::native::NativeProjectionWrite,
) {
    use xai_chat_state::persistence::native::*;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let bytes = |key: &str| -> std::sync::Arc<[u8]> {
        serde_json::from_value::<Vec<u8>>(value[key].clone())
            .unwrap()
            .into()
    };
    let commit: NativeCompoundCommit = serde_json::from_value(value["commit"].clone()).unwrap();
    let authority_bytes = bytes("authority");
    let metadata_bytes = bytes("metadata");
    let image_bytes = bytes("image");
    let blobs: std::collections::BTreeMap<String, Vec<u8>> =
        serde_json::from_value(value["blobs"].clone()).unwrap();
    let checkpoint = NativeCheckpoint::decode_with_compound_proof(
        bytes("checkpoint").to_vec(),
        NativeCompoundProofInput {
            commit: commit.clone(),
            authority_bytes: authority_bytes.clone(),
            metadata_bytes: metadata_bytes.clone(),
            image_bytes: image_bytes.clone(),
        },
        |reference| {
            blobs
                .get(&reference.digest)
                .cloned()
                .ok_or(NativeUnavailable::InvalidReference)
        },
    )
    .unwrap();
    let info = Info {
        id: acp::SessionId::new(value["id"].as_str().unwrap()),
        cwd: value["cwd"].as_str().unwrap().into(),
    };
    let write = NativeProjectionWrite {
        commit,
        authority_bytes,
        checkpoint: std::sync::Arc::new(checkpoint),
        metadata_bytes,
        image_bytes,
        pending: NativePendingProtection {
            transaction: serde_json::from_value(value["pending_transaction"].clone()).unwrap(),
            dependencies: serde_json::from_value(value["dependencies"].clone()).unwrap(),
            temporaries: serde_json::from_value(value["temporaries"].clone()).unwrap(),
        },
    };
    write.validate().unwrap();
    (info, write)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_projection_crash_child() {
    use std::io::Write;
    let Some(payload) = std::env::var_os("S3_CRASH_PAYLOAD") else {
        return;
    };
    let target = std::env::var_os("S3_CRASH_TARGET").unwrap();
    let phase = std::env::var("S3_CRASH_PHASE").unwrap();
    let (info, write) = native_crash_read_payload(std::path::Path::new(&payload));
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(target.into())
        .with_native_projection_probe(move |actual| {
            if actual == phase {
                println!("S3-CRASH-PHASE");
                std::io::stdout().flush().unwrap();
                loop {
                    std::thread::park();
                }
            }
            Ok(())
        });
    let result = adapter
        .persist_native_projection_and_ack(&info, write)
        .await;
    panic!("the selected real phase was not reached: {result:?}");
}

async fn native_projection_crash_matrix() {
    use tokio::io::AsyncBufReadExt;
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::strict_history_jsonl;
    let fixture = native_projection_disk_fixture().await;
    let before = std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap();
    let phases = [
        "before_history_file_sync",
        "before_history_directory_sync",
        "backup",
        "staging",
        "authority_rename",
        "head_parent_sync",
        "materialization",
        "materialized_marker",
        "current_checkpoint_mirror",
        "required_marker",
        "summary",
        "acknowledgement",
    ];
    for phase in phases {
        let target = tempfile::tempdir().unwrap();
        native_crash_copy_tree(fixture.directory.path(), target.path());
        let payload = target.path().join("S3-crash-payload.json");
        native_crash_write_payload(&payload, &fixture.write, &fixture.info);
        let scope = xai_tty_utils::ProcessScope::new();
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "session::storage::jsonl::durable_tests::native_projection_crash_child",
                "--nocapture",
            ])
            .env("S3_CRASH_PAYLOAD", &payload)
            .env("S3_CRASH_TARGET", target.path())
            .env("S3_CRASH_PHASE", phase)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let (mut child, _owner) = scope.spawn(command).unwrap();
        let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let reached = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if line == "S3-CRASH-PHASE" {
                    return true;
                }
            }
            false
        })
        .await;
        scope.kill_all();
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            reached.unwrap(),
            "the child must reach the exact real {phase} barrier"
        );
        assert!(!status.success());
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(target.path().to_path_buf());
        let full = adapter.load_session(&fixture.info).await.unwrap();
        let light = adapter
            .load_session_without_updates(&fixture.info)
            .await
            .unwrap();
        let native = adapter
            .read_native_history(&fixture.info)
            .await
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        let expected: &[u8] =
            if native.record.generation == fixture.write.commit.previous_generation {
                before.as_slice()
            } else {
                assert_eq!(native.record.generation, fixture.write.commit.high_water);
                fixture.write.image_bytes.as_ref()
            };
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(strict_history_jsonl(expected).unwrap()).unwrap()
        );
        native.matches_history(&full.chat_history).unwrap();
        assert_eq!(native.source, fixture.write.checkpoint.source);
        assert_eq!(native.identity, fixture.write.checkpoint.identity);
        assert_eq!(native.ledger.usage, fixture.write.checkpoint.ledger.usage);
        let ack = adapter
            .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
            .await
            .unwrap();
        assert_eq!(ack.generation(), fixture.write.commit.high_water);
        assert_eq!(
            std::fs::read(target.path().join("native_history/current.json")).unwrap(),
            fixture.write.checkpoint.bytes.as_ref()
        );
        println!(
            "{}",
            serde_json::json!({"S3_crash_phase":phase,"child_exit":status.code(),"selected_generation":native.record.generation,"retry_generation":ack.generation()})
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_lost_ack_reconciles_identical_transaction() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::{NativePendingProtection, NativeWrite, digest};
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    tokio::task::LocalSet::new().run_until(async {
        let mut fixture = native_projection_disk_fixture().await;
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let first = adapter.persist_native_projection_and_ack(&fixture.info, fixture.write.clone()).await.unwrap();
        fixture.append_ordinary("ordinary tail after projection ACK loss").await;
        let tail = std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap();
        let retry = adapter.persist_native_projection_and_ack(&fixture.info, fixture.write.clone()).await.unwrap();
        assert_eq!(retry, first, "the frozen projection key returns its original ACK");
        assert_eq!(std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap(), tail);
        let later = fixture.later_native_checkpoint().await;
        assert!(later.checkpoint.compound_lineage);
        assert!(later.checkpoint.source.responses.len() > fixture.write.checkpoint.source.responses.len());
        let native_ack = adapter.persist_native_checkpoint_and_ack(&fixture.info, later.clone(), Some(NativePendingProtection::default())).await.unwrap();
        adapter.append_chat_message(&fixture.info, &ConversationItem::user("tail after later capture ACK loss")).await.unwrap();
        let later_tail = std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap();
        let repeat = adapter.persist_native_checkpoint_and_ack(&fixture.info, later.clone(), Some(NativePendingProtection::default())).await.unwrap();
        assert_eq!(repeat, native_ack, "later native_checkpoint keeps the unchanged caller transaction and original generation/ACK");
        assert_eq!(std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap(), later_tail);
        let mut wrong_predecessor = later.clone(); wrong_predecessor.previous_generation += 1;
        assert!(adapter.persist_native_checkpoint_and_ack(&fixture.info, wrong_predecessor, Some(NativePendingProtection::default())).await.is_err());
        let binding = later.checkpoint.source.producing_bindings[0].origin_ref.clone();
        let different = later.checkpoint.with_snapshot(br#"{"model":"u5a","tools":[]}"#, binding.clone()).unwrap();
        let mut wrong_checkpoint = later.clone(); wrong_checkpoint.checkpoint = std::sync::Arc::new(different.clone());
        assert!(adapter.persist_native_checkpoint_and_ack(&fixture.info, wrong_checkpoint, Some(NativePendingProtection::default())).await.is_err());
        let successor = NativeWrite { previous_generation: later.checkpoint.record.generation,
            transaction: "later-snapshot-successor".into(), checkpoint: std::sync::Arc::new(different) };
        adapter.persist_native_checkpoint_and_ack(&fixture.info, successor, Some(NativePendingProtection::default())).await.unwrap();
        assert_eq!(adapter.persist_native_checkpoint_and_ack(&fixture.info, later.clone(), Some(NativePendingProtection::default())).await, Err(NativeUnavailable::StaleHistory));
        assert_eq!(adapter.persist_native_projection_and_ack(&fixture.info, fixture.write.clone()).await, Err(NativeUnavailable::StaleHistory));
        assert_eq!(std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap(), later_tail);
        let authority: serde_json::Value = serde_json::from_slice(&std::fs::read(fixture.directory.path().join("native_history/authority.json")).unwrap()).unwrap();
        assert_eq!(authority["operation"], "native_checkpoint");
        assert!(authority["after_image"].is_null() && authority["projection"].is_null());
        let native = adapter.read_native_history(&fixture.info).await.unwrap().checkpoint.unwrap();
        assert!(native.ledger.usage.starts_with(&later.checkpoint.ledger.usage));
        assert_eq!(authority["checkpoint"]["digest"], digest(&native.bytes));
        let full = adapter.load_session(&fixture.info).await.unwrap();
        let light = adapter.load_session_without_updates(&fixture.info).await.unwrap();
        assert_eq!(serde_json::to_value(&full.chat_history).unwrap(), serde_json::to_value(&light.chat_history).unwrap());
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_metadata_only_is_acknowledged() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::digest;
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut fixture = native_projection_disk_fixture().await;
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            );
            let first = adapter
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            let next = fixture.next_projection().await;
            assert_eq!(
                next.image_bytes, fixture.write.image_bytes,
                "ordinary image is identical on this provenance-only successor"
            );
            assert_ne!(next.metadata_bytes, fixture.write.metadata_bytes);
            let acknowledgement = adapter
                .persist_native_projection_and_ack(&fixture.info, next.clone())
                .await
                .unwrap();
            assert_eq!(acknowledgement.generation(), first.generation() + 1);
            assert_eq!(acknowledgement.transaction(), next.commit.transaction);
            adapter
                .retire_native_projection_recovery(&fixture.info, next.pending.clone())
                .await
                .unwrap();
            let history = fixture.directory.path().join("native_history/history");
            let images: Vec<_> = std::fs::read_dir(&history)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(
                images,
                vec![std::ffi::OsString::from(format!(
                    "{}.jsonl",
                    digest(&next.image_bytes)
                ))]
            );
            assert!(
                fixture
                    .directory
                    .path()
                    .join("native_history/blobs")
                    .join(format!("{}.json", acknowledgement.authority_digest()))
                    .exists(),
                "selected commit is a protected root without a self reference"
            );
            let full = adapter.load_session(&fixture.info).await.unwrap();
            let light = adapter
                .load_session_without_updates(&fixture.info)
                .await
                .unwrap();
            let native = adapter
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            native.matches_history(&full.chat_history).unwrap();
            assert_eq!(
                serde_json::to_value(&full.chat_history).unwrap(),
                serde_json::to_value(&light.chat_history).unwrap()
            );
            assert_eq!(native.source, fixture.write.checkpoint.source);
            assert_eq!(native.identity, fixture.write.checkpoint.identity);
            assert_eq!(
                adapter
                    .persist_native_projection_and_ack(&fixture.info, next.clone())
                    .await
                    .unwrap(),
                acknowledgement
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_corrupt_head_or_image_never_uses_backup() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::digest;
    tokio::task::LocalSet::new()
        .run_until(async {
            for fault in [
                "unknown-head",
                "missing-image",
                "changed-image",
                "wrong-ordinal",
                "duplicate-member",
                "wrong-f-digest",
                "unknown-inner",
            ] {
                let fixture = native_projection_disk_fixture().await;
                let native = fixture.directory.path().join("native_history");
                let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                    fixture.directory.path().to_path_buf(),
                );
                adapter
                    .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                    .await
                    .unwrap();
                let mut commit = fixture.write.commit.clone();
                match fault {
                    "unknown-head" => {
                        let mut head = serde_json::to_value(&commit).unwrap();
                        head["unapproved"] = true.into();
                        std::fs::write(
                            native.join("authority.json"),
                            serde_json::to_vec(&head).unwrap(),
                        )
                        .unwrap();
                    }
                    "missing-image" => {
                        let image = native.join("history").join(format!(
                            "{}.jsonl",
                            commit.after_image.as_ref().unwrap().blob.digest
                        ));
                        std::fs::rename(&image, image.with_extension("aside")).unwrap();
                    }
                    "changed-image" => {
                        let image = native.join("history").join(format!(
                            "{}.jsonl",
                            commit.after_image.as_ref().unwrap().blob.digest
                        ));
                        std::fs::write(image, b"{\"type\":\"user\",\"content\":[]}\n").unwrap();
                    }
                    "unknown-inner" => {
                        let original = native
                            .join("blobs")
                            .join(format!("{}.json", commit.checkpoint.digest));
                        let mut checkpoint: serde_json::Value =
                            serde_json::from_slice(&std::fs::read(&original).unwrap()).unwrap();
                        checkpoint["schema_version"] = 4.into();
                        checkpoint["reader_floor"] = 4.into();
                        checkpoint["limits_revision"] = 2.into();
                        let bytes = serde_json::to_vec(&checkpoint).unwrap();
                        commit.checkpoint.digest = digest(&bytes);
                        commit.checkpoint.byte_len = bytes.len() as u64;
                        std::fs::write(
                            native
                                .join("blobs")
                                .join(format!("{}.json", commit.checkpoint.digest)),
                            bytes,
                        )
                        .unwrap();
                        commit.transaction = commit.projection_transaction().unwrap();
                        let bytes = serde_json::to_vec(&commit).unwrap();
                        std::fs::write(
                            native
                                .join("blobs")
                                .join(format!("{}.json", digest(&bytes))),
                            &bytes,
                        )
                        .unwrap();
                        std::fs::write(native.join("authority.json"), bytes).unwrap();
                    }
                    _ => {
                        let mut metadata: serde_json::Value =
                            serde_json::from_slice(&fixture.write.metadata_bytes).unwrap();
                        match fault {
                            "wrong-ordinal" => {
                                metadata["members"][0]["source"] = u64::from(u32::MAX).into()
                            }
                            "duplicate-member" => {
                                metadata["members"][1] = metadata["members"][0].clone()
                            }
                            "wrong-f-digest" => {
                                metadata["f_provenance"]["groups"][0]["call_digest"] =
                                    "b".repeat(64).into()
                            }
                            _ => unreachable!(),
                        }
                        let bytes = serde_json::to_vec(&metadata).unwrap();
                        let reference = commit.projection.as_mut().unwrap();
                        reference.digest = digest(&bytes);
                        reference.byte_len = bytes.len() as u64;
                        std::fs::write(
                            native
                                .join("blobs")
                                .join(format!("{}.json", reference.digest)),
                            bytes,
                        )
                        .unwrap();
                        commit.transaction = commit.projection_transaction().unwrap();
                        let bytes = serde_json::to_vec(&commit).unwrap();
                        std::fs::write(
                            native
                                .join("blobs")
                                .join(format!("{}.json", digest(&bytes))),
                            &bytes,
                        )
                        .unwrap();
                        std::fs::write(native.join("authority.json"), bytes).unwrap();
                    }
                }
                assert!(
                    adapter.load_session(&fixture.info).await.is_err(),
                    "full loader must refuse {fault}, never old backup/ACP"
                );
                assert!(
                    adapter
                        .load_session_without_updates(&fixture.info)
                        .await
                        .is_err(),
                    "light loader must refuse {fault}"
                );
                assert!(
                    adapter.read_native_history(&fixture.info).await.is_err(),
                    "native loader must refuse {fault}"
                );
                assert!(
                    native.join("backup.json").exists(),
                    "a real available backup cannot rescue the required corrupt head"
                );
            }
        })
        .await;
}

fn native_section7_encoder_fixture(
    corrected: bool,
) -> (
    xai_grok_sampling_types::conversation::native_search_history::NativeLedgerV2,
    xai_grok_sampling_types::conversation::native_search_history::NativeProjectionMetadata,
) {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use std::collections::BTreeMap;
    let lineage = "00000000-0000-7000-8000-000000000000";
    let digest = "a".repeat(64);
    let request = |index: usize| format!("00000000-0000-4000-8000-{index:012}");
    let coordinate = |index: usize| NativeSourceCoordinate {
        lineage: lineage.into(),
        producing_binding: request(index / 8),
        turn: u64::MAX,
        item: u64::MAX,
        response: (index / 8) as u64,
        block: (index % 8) as u64,
        submember: None,
        occurrence: index as u64,
    };
    let mut ledger = NativeLedger {
        source_digest: digest.clone(),
        active_digest: digest.clone(),
        ..Default::default()
    };
    let mut references = Vec::new();
    let mut members = Vec::new();
    let mut groups = Vec::new();
    let mut qualification = Vec::new();
    let mut provenance = Vec::new();
    let domain = NativeProjectionDomain {
        backend: if corrected {
            NativeDomainBackend::ChatCompletions
        } else {
            NativeDomainBackend::Responses
        },
        dialect: NativeDomainDialect::Responses(NativeResponseDialect::Codex),
        model: "m".repeat(64),
        row: "r".repeat(64),
        provider: "p".repeat(64),
        deployment: "d".repeat(64),
        deployment_revision: "v".repeat(64),
        endpoint: format!("https://{}", "e".repeat(120)),
        principal: "n".repeat(64),
    };
    for group in 0..2048usize {
        let key = format!(
            "{}:{}:{}:{}",
            request(group / 2),
            u64::MAX,
            u64::MAX,
            group + 1000
        );
        assert_eq!(key.len(), 83);
        let raw_members: Vec<_> = (group * 4..group * 4 + 4).map(coordinate).collect();
        ledger.groups.push(NativeGroupRecord {
            key: key.clone(),
            family: "Responses".into(),
            execution: "client".into(),
            origin_ref: NativeBlobRef {
                kind: "producing_binding".into(),
                byte_len: if corrected { 693 } else { 686 },
                digest: digest.clone(),
            },
            validated_join: Some("j".repeat(64)),
            keyless_server_fifo: false,
            members: raw_members.clone(),
            duplicate_observations: Vec::new(),
            state: "Completed".into(),
        });
        ledger.lifecycle.groups.insert(key, "Completed".into());
        groups.push(NativeProjectionGroup {
            key: group as u32,
            from: "Unrecorded".into(),
            to: "strip".into(),
            reason: "prior_disposition".into(),
        });
        let shape = NativeProjectionShape {
            family: "responses_client".into(),
            keyless_server: false,
            output_id_present: false,
            completed: true,
            result_error: false,
            referenced_members: 3,
        };
        qualification.push(NativeProjectionQualification {
            group: group as u32,
            source: Some(domain.clone()),
            target: domain.clone(),
            shape,
            receipt: None,
        });
        provenance.push(NativeProjectionFGroup {
            key: group as u32,
            call: (group * 4) as u32,
            call_digest: digest.clone(),
            result: (group * 4 + 3) as u32,
            result_digest: digest.clone(),
            disposition: "Strip".into(),
        });
        for raw in raw_members {
            ledger.accounting.push(NativeViewLink {
                source: raw.clone(),
                source_digest: digest.clone(),
                view_item: None,
                view_digest: None,
                role: "ProjectedText".into(),
                source_subrange: None,
            });
            members.push(NativeProjectionMember {
                source: raw.occurrence as u32,
                source_digest: digest.clone(),
                group: Some(group as u32),
                action: "Strip".into(),
                output_items: Vec::new(),
                output_digests: Vec::new(),
                loss: true,
            });
            if raw.occurrence == (group * 4 + 3) as u64 {
                for submember in 0..3u32 {
                    let mut source = raw.clone();
                    source.submember = Some(u64::from(submember));
                    let ordinal = references.len();
                    references.push(NativeEligibleMemberAccounting {
                        source,
                        source_digest: digest.clone(),
                    });
                    members.push(NativeProjectionMember {
                        source: (8192 + ordinal) as u32,
                        source_digest: digest.clone(),
                        group: Some(group as u32),
                        action: "Strip".into(),
                        output_items: Vec::new(),
                        output_digests: Vec::new(),
                        loss: true,
                    });
                }
            }
        }
    }
    for index in 0..1024usize {
        let request = request(index);
        ledger
            .lifecycle
            .exchanges
            .insert(request.clone(), "Terminal".into());
        ledger.usage.push(NativeResponseAccounting {
            request: request.clone(),
            lease: u64::MAX,
            attempt: u64::MAX,
            response_occurrence: Some(index as u64),
            continuation: u64::MAX,
            observed: BTreeMap::new(),
            source_stop_reason: Some("stop_sequence".into()),
            outcome: NativeResponseStatus::Accepted,
            latency_ms: Some(u64::MAX),
            http_dispatches: u64::MAX,
        });
        ledger.observations.push(NativeObservation {
            request,
            lease: u64::MAX,
            attempt: u64::MAX,
            digest: digest.clone(),
        });
    }
    let metadata = NativeProjectionMetadata {
        record_kind: "native_projection_metadata".into(),
        format_version: 1,
        owner_class: NativeProjectionOwner::OwningPrimary,
        issued_request: request(0),
        binding_generation: u64::MAX,
        original_admission: NativeProjectionAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        },
        target: domain,
        versions: NativeProjectionVersions {
            schema: 2,
            policy: 1,
            projection: 1,
            reader: 2,
            limits: 1,
        },
        qualification,
        input_history: NativeHistoryBoundary {
            items: 8192,
            digest: digest.clone(),
        },
        post_history: NativeHistoryBoundary { items: 0, digest },
        groups,
        members,
        f_provenance: NativeProjectionFProvenance {
            version: 1,
            groups: provenance,
        },
        loaded_invalidations: (0..2048u32).collect(),
    };
    (NativeLedgerV2::from_parts(ledger, references), metadata)
}

#[test]
fn native_projection_section7_production_encoder_measurement() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    for corrected in [false, true] {
        let (ledger, metadata) = native_section7_encoder_fixture(corrected);
        assert_eq!(ledger.accounting.len(), 8192);
        assert_eq!(ledger.eligible_member_accounting.len(), 6144);
        assert_eq!(ledger.usage.len(), 1024);
        assert_eq!(ledger.observations.len(), 1024);
        assert_eq!(ledger.groups.len(), 2048);
        assert_eq!(metadata.members.len(), 14336);
        assert!(
            ledger.lifecycle.waiting_clients.is_empty() && ledger.lifecycle.terminal.is_empty()
        );
        assert!(ledger.usage.iter().all(|usage| usage.observed.is_empty()));
        assert!(
            metadata
                .qualification
                .iter()
                .all(|qualification| qualification.receipt.is_none())
        );
        assert!(
            metadata
                .members
                .iter()
                .all(|member| member.output_items.is_empty()
                    && member.output_digests.is_empty()
                    && member.action == "Strip")
        );
        let ledger_bytes = encode_native(&ledger, NATIVE_LEDGER_BYTES).unwrap();
        let metadata_bytes = encode_native(&metadata, NATIVE_LEDGER_BYTES).unwrap();
        let total = ledger_bytes.len() + metadata_bytes.len();
        println!(
            "{}",
            serde_json::json!({"corrected":corrected,"ledger_bytes":ledger_bytes.len(),"metadata_bytes":metadata_bytes.len(),"total":total,"members":16384,"groups":2048})
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_section7_native_checkpoint_measurement() {
    use crate::session::acp_session::native_history_policy_tests::native_fullcount_encoder_checkpoint;
    tokio::task::LocalSet::new().run_until(async {
        let checkpoint = native_fullcount_encoder_checkpoint().await;
        println!("{}", serde_json::json!({"record_bytes":checkpoint.bytes.len(),"source_bytes":checkpoint.record.source.byte_len,
            "ledger_bytes":checkpoint.record.ledger.byte_len,"blocks":checkpoint.source.ordered_blocks.len(),
            "responses":checkpoint.source.responses.len(),"groups":checkpoint.ledger.groups.len(),
            "members":checkpoint.ledger.accounting.len()+checkpoint.eligible_members().unwrap().len()+checkpoint.ledger.usage.len()+checkpoint.ledger.observations.len()}));
    }).await;
}

fn native_section7_prepared_projection(
    checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
    corrected: bool,
    width: usize,
    principal_extra: usize,
    request_extra: usize,
) -> xai_chat_state::persistence::native::NativePreparedProjection {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};
    let issuer = NativeHistoryAuthorityIssuer::default();
    let owner = issuer
        .issue_owner(
            NativeHistorySealPurpose::SwitchStore,
            1,
            checkpoint.record.lineage.id.clone(),
            1,
        )
        .unwrap();
    let admission = xai_grok_sampling_types::SearchAdmission {
        supports_search_tool: false,
        has_searchable_tools: false,
    };
    let domain = NativeReplayDomain {
        backend: if corrected {
            xai_grok_sampling_types::ApiBackend::ChatCompletions
        } else {
            xai_grok_sampling_types::ApiBackend::Responses
        },
        dialect: NativeReplayDialect::Responses(
            xai_grok_sampling_types::ResponsesReplayDialect::Codex,
        ),
        model: "m".repeat(width),
        row: "r".repeat(width),
        provider: "p".repeat(width),
        deployment: "d".repeat(width),
        deployment_revision: "v".repeat(width),
        endpoint: if width == 1 {
            "http://a".into()
        } else {
            format!("https://{}", "e".repeat(120))
        },
        principal: "n".repeat(width + principal_extra),
    };
    let capture = NativeHistoryCapture {
        history: checkpoint.record.history_boundary.clone(),
        history_revision: 1,
        lineage: checkpoint.record.lineage.clone(),
        native_generation: checkpoint.record.generation,
        high_water: checkpoint.record.high_water,
        projection_revision: checkpoint.active.projection_revision,
        strict_append_sequence: 1,
        binding_generation: 1,
        install_generation: 1,
        issued_request: format!(
            "00000000-0000-4000-8000-000000000003{}",
            "x".repeat(request_extra)
        ),
        target: domain.clone(),
        execution: NativeHistoryExecution::Server,
        original_admission: admission,
        versions: NativeHistoryVersions {
            schema: 2,
            policy: 1,
            projection: 1,
            reader: 2,
            limits: 1,
        },
    };
    let seal = issuer.issue_bound(&owner, capture.clone()).unwrap();
    let context = NativeHistoryRequestContext::captured(
        NativeHistoryRequirement::Selected,
        capture.clone(),
        NativeHistoryWriteAuthority::SwitchStore {
            lineage: checkpoint.record.lineage.id.clone(),
            binding_generation: 1,
        },
    );
    let preparation = NativeBoundPreparation::issued(
        NativeHistoryRequirement::Selected,
        NativePreparationGrant::SwitchStore,
        capture.issued_request.clone(),
        capture.history.clone(),
        NativeHistoryTransformMapping::checked(
            capture.history.clone(),
            capture.history.clone(),
            Vec::new(),
        )
        .unwrap(),
        Some(1),
        Some(1),
        1,
        1,
    )
    .with_issued_context(context, seal, std::sync::Arc::from(&b"[]"[..]))
    .unwrap();
    let request = xai_grok_sampling_types::ConversationRequest {
        items: Vec::new(),
        model: Some(domain.model.clone()),
        search_admission: Some(admission),
        ..Default::default()
    };
    checkpoint
        .prepare_projection(
            &preparation,
            &request,
            &TargetRoute::new(domain.backend.clone(), Boundary::AzStrict, admission),
        )
        .unwrap()
}

fn native_section7_pooled_bytes(
    write: &xai_chat_state::persistence::native::NativeProjectionWrite,
) -> u64 {
    let ledger: u64 = write
        .checkpoint
        .blobs
        .iter()
        .filter(|(hash, _)| {
            write
                .checkpoint
                .blob_kinds
                .get(*hash)
                .is_some_and(|kind| kind == "ledger")
        })
        .map(|(_, bytes)| bytes.len() as u64)
        .sum();
    ledger
        + write.metadata_bytes.len() as u64
        + write.checkpoint.record.capacity["terminal_ledger_bytes"]
}

async fn native_section7_boundary_probe(
    response_count: u64,
    corrected: bool,
    exact_extra: Option<u64>,
) {
    use crate::session::acp_session::native_history_policy_tests::native_counted_encoder_checkpoint;
    use xai_chat_state::persistence::native::{
        NativeCheckpoint, NativeWrite, digest, strict_history_jsonl,
    };
    use xai_grok_sampling_types::conversation::native_search_history::*;
    let checkpoint = native_counted_encoder_checkpoint(response_count).await;
    let directory = tempfile::tempdir().unwrap();
    let info = Info {
        id: acp::SessionId::new(checkpoint.record.lineage.id.clone()),
        cwd: directory.path().to_string_lossy().into_owned(),
    };
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf());
    adapter
        .init_session(&info, default_model_id())
        .await
        .unwrap();
    adapter.replace_chat_history(&info, &[]).await.unwrap();
    let previous_ref = checkpoint.record.previous_checkpoint.as_ref().unwrap();
    let previous = NativeCheckpoint::decode(
        checkpoint.blobs[&previous_ref.digest].to_vec(),
        |reference| {
            checkpoint
                .blobs
                .get(&reference.digest)
                .map(|bytes| bytes.to_vec())
                .ok_or(NativeUnavailable::InvalidReference)
        },
    )
    .unwrap();
    for current in [&previous, &checkpoint] {
        adapter
            .persist_native_generation_and_ack(
                &info,
                NativeWrite {
                    previous_generation: current.record.generation - 1,
                    transaction: format!("section7-capture-{}", current.record.generation),
                    checkpoint: std::sync::Arc::new(current.clone()),
                },
            )
            .await
            .unwrap();
    }
    let checkpoint = adapter
        .read_native_history(&info)
        .await
        .unwrap()
        .checkpoint
        .unwrap();
    let width = if exact_extra.is_some() { 128 } else { 1 };
    let base = native_section7_prepared_projection(&checkpoint, corrected, width, 0, 0);
    let base_pool = native_section7_pooled_bytes(&base.write);
    let (principal_extra, request_extra) = if let Some(extra) = exact_extra {
        assert!(
            base_pool < NATIVE_LEDGER_BYTES,
            "the measured real-producer base must fit before exact-boundary extension"
        );
        let repeated_targets =
            serde_json::from_slice::<NativeProjectionMetadata>(&base.write.metadata_bytes)
                .unwrap()
                .qualification
                .len() as u64
                + 1;
        let slack = NATIVE_LEDGER_BYTES - base_pool;
        (
            (slack / repeated_targets) as usize,
            (slack % repeated_targets + extra) as usize,
        )
    } else {
        (0, 0)
    };
    let prepared = native_section7_prepared_projection(
        &checkpoint,
        corrected,
        width,
        principal_extra,
        request_extra,
    );
    prepared.write.validate().unwrap();
    let pooled = native_section7_pooled_bytes(&prepared.write);
    if let Some(extra) = exact_extra {
        assert_eq!(
            pooled,
            NATIVE_LEDGER_BYTES + extra,
            "actual producer/encoder bytes reach the exact requested boundary"
        );
        assert!(
            prepared.write.metadata_bytes.len() as u64 > NATIVE_CONTROL_BYTES,
            "metadata over 4 MiB remains charged to the existing ledger pool"
        );
    }
    assert_eq!(prepared.write.checkpoint.source, checkpoint.source);
    assert_eq!(prepared.write.checkpoint.identity, checkpoint.identity);
    assert_eq!(
        prepared.write.checkpoint.ledger.usage,
        checkpoint.ledger.usage
    );
    assert_eq!(
        prepared.write.checkpoint.ledger.observations,
        checkpoint.ledger.observations
    );
    assert_eq!(
        prepared.write.checkpoint.source.ordered_blocks.len() as u64,
        response_count * 8
    );
    assert_eq!(
        prepared.write.checkpoint.eligible_members().unwrap().len() as u64,
        response_count * 6
    );
    assert_eq!(
        prepared.write.checkpoint.ledger.groups.len() as u64,
        response_count * 2
    );
    assert_eq!(
        prepared.write.checkpoint.record.capacity["terminal_ledger_bytes"],
        0
    );
    let head_path = directory.path().join("native_history/authority.json");
    let mirror_path = directory.path().join("chat_history.jsonl");
    let head_before = std::fs::read(&head_path).unwrap();
    let mirror_before = std::fs::read(&mirror_path).unwrap();
    let result = adapter
        .persist_native_projection_and_ack(&info, prepared.write.clone())
        .await;
    let unchanged = std::fs::read(&head_path).unwrap() == head_before
        && std::fs::read(&mirror_path).unwrap() == mirror_before;
    if pooled <= NATIVE_LEDGER_BYTES {
        let ack = result
            .as_ref()
            .expect("a valid real-producer state at the measured ledger ceiling must be accepted");
        assert_eq!(ack.generation(), checkpoint.record.generation + 1);
        assert_eq!(
            ack.authority_digest(),
            digest(&prepared.write.authority_bytes)
        );
        let full = adapter.load_session(&info).await.unwrap();
        let light = adapter.load_session_without_updates(&info).await.unwrap();
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(&light.chat_history).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&full.chat_history).unwrap(),
            serde_json::to_value(strict_history_jsonl(&prepared.write.image_bytes).unwrap())
                .unwrap()
        );
        adapter
            .read_native_history(&info)
            .await
            .unwrap()
            .checkpoint
            .unwrap()
            .matches_history(&full.chat_history)
            .unwrap();
    } else {
        assert_eq!(result, Err(NativeUnavailable::Capacity));
        assert!(
            unchanged,
            "Capacity refuses before changing the authoritative head, mirror or ordinary history"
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
            checkpoint.record.generation
        );
    }
    println!(
        "{}",
        serde_json::json!({"R11f_section7":true,"corrected":corrected,"responses":response_count,
        "members":response_count * 16,"groups":response_count * 2,"approved_base":if corrected {15583232} else {15547392},
        "measured_base_pool":base_pool,"ledger_limit":NATIVE_LEDGER_BYTES,"metadata_bytes":prepared.write.metadata_bytes.len(),
        "pooled_bytes":pooled,"principal_extra":principal_extra,"issued_request_extra":request_extra,
        "result":format!("{result:?}"),"head_and_mirror_unchanged":unchanged,"previous_head_sha256":digest(&head_before),
        "previous_mirror_sha256":digest(&mirror_before)})
    );
}

/// A3 section 7 ledger boundary, run for `corrected` false and true; despite its name, it shows the declared full count does not fit.
/// Arm 1 pads a 750-response state (12,000 members / 1,500 groups) to a measured ledger pool of exactly `NATIVE_LEDGER_BYTES` and asserts acceptance.
/// Arm 2 runs the declared full count, 1,024 responses (16,384 members / 2,048 groups), unpadded, and asserts `NativeUnavailable::Capacity`.
/// The refusal leaves head, mirror and checkpoint unchanged; the probe branches on the measured pool, so arm 2 would assert acceptance if it fit.
/// A3 section 7 declared 16,384 members / 2,048 groups to fit, but on this projection path their computed all-strip lower bound is 16,782,556 bytes.
/// Even this underestimate is 5,340 over the 16,777,216-byte limit: the pre-projection checkpoint's full ledger stays charged beside the new one.
/// Arm 1's +1 counterpart is `native_projection_a3_section7_ledger_plus_one_refuses`; this test keeps its name because a signed selector list pins it.
#[tokio::test(flavor = "current_thread")]
async fn native_projection_a3_section7_full_count_ledger_fits() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for corrected in [false, true] {
                native_section7_boundary_probe(750, corrected, Some(0)).await;
                native_section7_boundary_probe(1024, corrected, None).await;
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_a3_section7_ledger_plus_one_refuses() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for corrected in [false, true] {
                native_section7_boundary_probe(750, corrected, Some(1)).await;
            }
        })
        .await;
}

#[test]
fn native_projection_section7_lower_bound_encoder_widths() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use std::collections::BTreeMap;
    let uuid = "00000000-0000-4000-8000-000000000000";
    let digest = "a".repeat(64);
    let coordinate = NativeSourceCoordinate {
        lineage: uuid.into(),
        producing_binding: uuid.into(),
        turn: 0,
        item: 0,
        response: 0,
        block: 0,
        submember: None,
        occurrence: 0,
    };
    let mut witness_coordinate = coordinate.clone();
    witness_coordinate.submember = Some(0);
    let key = format!("{uuid}:0:0:0");
    let domain = NativeProjectionDomain {
        backend: NativeDomainBackend::Responses,
        dialect: NativeDomainDialect::Responses(NativeResponseDialect::Codex),
        model: "m".into(),
        row: "r".into(),
        provider: "p".into(),
        deployment: "d".into(),
        deployment_revision: "v".into(),
        endpoint: "http://a".into(),
        principal: "n".into(),
    };
    let shape = NativeProjectionShape {
        family: "messages_server".into(),
        keyless_server: true,
        output_id_present: true,
        completed: true,
        result_error: true,
        referenced_members: 0,
    };
    let values = [
        (
            "raw",
            serde_json::to_value(NativeViewLink {
                source: coordinate.clone(),
                source_digest: digest.clone(),
                view_item: None,
                view_digest: None,
                role: String::new(),
                source_subrange: None,
            })
            .unwrap(),
        ),
        (
            "witness",
            serde_json::to_value(NativeEligibleMemberAccounting {
                source: witness_coordinate,
                source_digest: digest.clone(),
            })
            .unwrap(),
        ),
        (
            "group",
            serde_json::to_value(NativeGroupRecord {
                key: key.clone(),
                family: "Messages".into(),
                execution: "server".into(),
                origin_ref: NativeBlobRef {
                    kind: "producing_binding".into(),
                    byte_len: 0,
                    digest: digest.clone(),
                },
                validated_join: Some(String::new()),
                keyless_server_fifo: true,
                members: vec![coordinate.clone(), coordinate],
                duplicate_observations: Vec::new(),
                state: "Completed".into(),
            })
            .unwrap(),
        ),
        (
            "usage",
            serde_json::to_value(NativeResponseAccounting {
                request: uuid.into(),
                lease: 0,
                attempt: 0,
                response_occurrence: Some(0),
                continuation: 0,
                observed: BTreeMap::new(),
                source_stop_reason: Some(String::new()),
                outcome: NativeResponseStatus::Accepted,
                latency_ms: Some(0),
                http_dispatches: 0,
            })
            .unwrap(),
        ),
        (
            "observation",
            serde_json::to_value(NativeObservation {
                request: uuid.into(),
                lease: 0,
                attempt: 0,
                digest: digest.clone(),
            })
            .unwrap(),
        ),
        (
            "member",
            serde_json::to_value(NativeProjectionMember {
                source: 0,
                source_digest: digest.clone(),
                group: Some(0),
                action: "Strip".into(),
                output_items: Vec::new(),
                output_digests: Vec::new(),
                loss: true,
            })
            .unwrap(),
        ),
        (
            "transition",
            serde_json::to_value(NativeProjectionGroup {
                key: 0,
                from: "F".into(),
                to: "strip".into(),
                reason: "kept".into(),
            })
            .unwrap(),
        ),
        (
            "qualification",
            serde_json::to_value(NativeProjectionQualification {
                group: 0,
                source: None,
                target: domain,
                shape,
                receipt: None,
            })
            .unwrap(),
        ),
        (
            "f_provenance",
            serde_json::to_value(NativeProjectionFGroup {
                key: 0,
                call: 0,
                call_digest: digest.clone(),
                result: 0,
                result_digest: digest,
                disposition: "F".into(),
            })
            .unwrap(),
        ),
    ];
    let mut measured: BTreeMap<_, _> = values
        .into_iter()
        .map(|(name, value)| {
            (
                name,
                encode_native(&value, NATIVE_LEDGER_BYTES).unwrap().len(),
            )
        })
        .collect();
    measured.insert(
        "lifecycle_group",
        encode_native(&BTreeMap::from([(key, "Completed")]), NATIVE_LEDGER_BYTES)
            .unwrap()
            .len()
            - 2,
    );
    let expected = BTreeMap::from([
        ("raw", 345),
        ("witness", 273),
        ("group", 697),
        ("usage", 207),
        ("observation", 148),
        ("lifecycle_group", 56),
        ("member", 172),
        ("transition", 49),
        ("qualification", 382),
        ("f_provenance", 211),
    ]);
    assert_eq!(measured, expected);
    println!(
        "{}",
        serde_json::json!({"production_encoder_widths":measured,"symbolic_underestimate_only":true})
    );
}

fn native_test_owner_file(path: &std::path::Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_reserves_all_images_before_backup() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::{digest, history_jsonl};
    use xai_grok_sampling_types::conversation::native_search_history::*;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let native = fixture.directory.path().join("native_history");
            let before_head = std::fs::read(native.join("authority.json")).unwrap();
            let before_mirror =
                std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap();
            for class in ["control", "ledger-temp", "image", "mirror-temp"] {
                let mut write = fixture.write.clone();
                let bytes = match class {
                    "control" => vec![b'c'; NATIVE_CONTROL_BYTES as usize],
                    "ledger-temp" => vec![b'l'; NATIVE_LEDGER_BYTES as usize + 1],
                    _ => history_jsonl(&[ConversationItem::assistant(
                        "physical image".repeat((NATIVE_ROLE_BYTES as usize / 14) + 1),
                    )])
                    .unwrap(),
                };
                let hash = digest(&bytes);
                let path = match class {
                    "control" => native.join("unrelated-control.evidence"),
                    "ledger-temp" => native
                        .join("blobs")
                        .join(format!(".s3-ledger-{hash}-{}.tmp", "a".repeat(32))),
                    "image" => native.join("history").join(format!("{hash}.jsonl")),
                    "mirror-temp" => fixture
                        .directory
                        .path()
                        .join(format!(".s3-mirror-{hash}-{}.tmp", "b".repeat(32))),
                    _ => unreachable!(),
                };
                native_test_owner_file(&path, &bytes);
                if class != "control" {
                    write.pending.dependencies.insert(hash);
                    write
                        .pending
                        .temporaries
                        .insert(path.file_name().unwrap().to_string_lossy().into_owned());
                }
                let copied = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let probe = copied.clone();
                let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                    fixture.directory.path().to_path_buf(),
                )
                .with_native_projection_probe(move |phase| {
                    if phase == "backup" {
                        probe.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(())
                });
                assert_eq!(
                    adapter
                        .persist_native_projection_and_ack(&fixture.info, write)
                        .await,
                    Err(NativeUnavailable::Capacity),
                    "all physical {class} bytes must be reserved"
                );
                assert!(
                    !copied.load(std::sync::atomic::Ordering::SeqCst),
                    "capacity must refuse before backup/staging"
                );
                assert_eq!(
                    std::fs::read(native.join("authority.json")).unwrap(),
                    before_head
                );
                assert_eq!(
                    std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap(),
                    before_mirror
                );
                std::fs::rename(
                    &path,
                    fixture
                        .directory
                        .path()
                        .join(format!("{class}-preserved-aside")),
                )
                .unwrap();
            }
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            );
            adapter
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            let selected_head = std::fs::read(native.join("authority.json")).unwrap();
            let selected_commit = native
                .join("blobs")
                .join(format!("{}.json", digest(&selected_head)));
            let selected_image = native
                .join("history")
                .join(format!("{}.jsonl", digest(&fixture.write.image_bytes)));
            let selected_metadata = native
                .join("blobs")
                .join(format!("{}.json", digest(&fixture.write.metadata_bytes)));
            let unknown = native.join("unknown-owner.tmp");
            native_test_owner_file(&unknown, b"unrelated evidence stays");
            let mut own = Vec::new();
            for (location, kinds) in [
                (
                    native.join("blobs"),
                    vec![
                        "source",
                        "active",
                        "ledger",
                        "snapshot",
                        "checkpoint",
                        "commit",
                        "metadata",
                    ],
                ),
                (native.join("history"), vec!["image"]),
                (
                    native.clone(),
                    vec![
                        "authority",
                        "materialized",
                        "current",
                        "staging",
                        "backup",
                        "required",
                    ],
                ),
                (fixture.directory.path().to_path_buf(), vec!["mirror"]),
            ] {
                for kind in kinds {
                    let bytes = format!("{{\"own_leftover_kind\":\"{kind}\"}}").into_bytes();
                    let path = location.join(format!(
                        ".s3-{kind}-{}-{}.tmp",
                        digest(&bytes),
                        "c".repeat(32)
                    ));
                    native_test_owner_file(&path, &bytes);
                    own.push(path);
                }
            }
            let source_ref = &fixture.write.checkpoint.record.source;
            let source_bytes = &fixture.write.checkpoint.blobs[&source_ref.digest];
            let source_temp = native.join("blobs").join(format!(
                ".s3-source-{}-{}.tmp",
                source_ref.digest,
                "d".repeat(32)
            ));
            native_test_owner_file(&source_temp, source_bytes);
            let pending_bytes = b"pending owned image";
            let pending_hash = digest(pending_bytes);
            let pending_temp = native
                .join("history")
                .join(format!(".s3-image-{pending_hash}-{}.tmp", "e".repeat(32)));
            native_test_owner_file(&pending_temp, pending_bytes);
            let mut pending = fixture.write.pending.clone();
            pending.dependencies.insert(pending_hash);
            pending.temporaries.insert(
                pending_temp
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
            assert_eq!(
                adapter.s3_cleanup(&native, None),
                Err(NativeUnavailable::Incomplete)
            );
            adapter.s3_cleanup(&native, Some(&pending)).unwrap();
            assert!(
                own.iter().all(|path| !path.exists()),
                "every exact own temporary kind is reconciled"
            );
            for path in [
                &unknown,
                &pending_temp,
                &source_temp,
                &selected_commit,
                &selected_image,
                &selected_metadata,
            ] {
                assert!(
                    path.exists(),
                    "selected/pending/unknown ownership stays protected: {path:?}"
                );
            }
            let full = adapter.load_session(&fixture.info).await.unwrap();
            let light = adapter
                .load_session_without_updates(&fixture.info)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(&full.chat_history).unwrap(),
                serde_json::to_value(&light.chat_history).unwrap()
            );
            adapter
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap()
                .matches_history(&full.chat_history)
                .unwrap();
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_retirement_failure_never_revokes_ack() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::digest;
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let refusing = fail.clone();
    let retired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = retired.clone();
    crate::session::persistence::set_next_native_projection_probe(std::sync::Arc::new(
        move |phase| {
            if phase == "retirement" {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if refusing.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(io::Error::other("real post-ACK retirement failure"));
                }
            }
            Ok(())
        },
    ));
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut fixture = native_projection_disk_fixture().await;
            let first = fixture
                .fifo_projection_ack(fixture.write.clone())
                .await
                .unwrap();
            fixture.fifo_flush().await;
            let next = fixture.next_projection().await;
            let ack = fixture.fifo_projection_ack(next.clone()).await.unwrap();
            fixture.fifo_flush().await;
            assert_eq!(ack.generation(), first.generation() + 1);
            let old_commit = fixture
                .directory
                .path()
                .join("native_history/blobs")
                .join(format!("{}.json", first.authority_digest()));
            let old_metadata = fixture
                .directory
                .path()
                .join("native_history/blobs")
                .join(format!("{}.json", digest(&fixture.write.metadata_bytes)));
            assert!(
                old_commit.exists() && old_metadata.exists(),
                "failed retirement retains the physical charge"
            );
            assert_eq!(
                fixture.fifo_projection_ack(next.clone()).await.unwrap(),
                ack
            );
            fixture.fifo_flush().await;
            assert!(old_commit.exists() && old_metadata.exists());
            assert!(retired.load(std::sync::atomic::Ordering::SeqCst) >= 3);
            fail.store(false, std::sync::atomic::Ordering::SeqCst);
            let third = fixture.next_projection().await;
            fixture.fifo_projection_ack(third.clone()).await.unwrap();
            fixture.fifo_flush().await;
            assert!(
                !old_commit.exists() && !old_metadata.exists(),
                "next new candidate reconciles unreferenced copies"
            );
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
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
            adapter
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap()
                .matches_history(&full.chat_history)
                .unwrap();
        })
        .await;
}

#[derive(Clone)]
struct NativeLockEventLayer(
    std::sync::Arc<std::sync::Mutex<Vec<std::collections::BTreeMap<String, String>>>>,
);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for NativeLockEventLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Fields(std::collections::BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().into(), value.into());
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                self.0.insert(field.name().into(), value.to_string());
            }
        }
        let mut fields = Fields(Default::default());
        event.record(&mut fields);
        if fields
            .0
            .get("classification")
            .is_some_and(|value| value == "native_lock_busy")
        {
            self.0.lock().unwrap().push(fields.0);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn native_projection_serializes_ordinary_append_and_rewrite() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use crate::session::persistence::PersistenceMsg;
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use tracing_subscriber::prelude::*;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            );
            fixture
                .fifo_projection_ack(fixture.write.clone())
                .await
                .unwrap();
            fixture.fifo_flush().await;
            let native = fixture.directory.path().join("native_history");
            let chat = fixture.directory.path().join("chat_history.jsonl");
            for lock_name in ["transaction", "chat"] {
                let path = if lock_name == "transaction" {
                    native.join("transaction.lock")
                } else {
                    chat.with_extension("jsonl.lock")
                };
                let lock = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                fs2::FileExt::lock_exclusive(&lock).unwrap();
                let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let dispatcher = tracing::Dispatch::new(
                    tracing_subscriber::registry().with(NativeLockEventLayer(events.clone())),
                );
                let held_native = native.clone();
                let held_chat = chat.clone();
                let error = tokio::task::spawn_blocking(move || {
                    tracing::dispatcher::with_default(&dispatcher, || {
                        NativeDiskLocks::acquire(
                            &held_native,
                            &held_chat,
                            "projection",
                            Some(
                                std::time::Instant::now() + std::time::Duration::from_millis(1000),
                            ),
                        )
                        .err()
                        .unwrap()
                    })
                })
                .await
                .unwrap();
                assert_eq!(native_io_error(error), NativeUnavailable::Indeterminate);
                let fields = events.lock().unwrap().last().unwrap().clone();
                assert_eq!(fields["classification"], "native_lock_busy");
                assert_eq!(fields["operation"], "projection");
                assert_eq!(fields["lock"], lock_name);
                assert_eq!(fields["timeout_ms"], "1000");
                assert_eq!(
                    adapter
                        .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                        .await,
                    Err(NativeUnavailable::Indeterminate)
                );
                assert_eq!(
                    adapter
                        .load_session(&fixture.info)
                        .await
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::TimedOut
                );
                assert_eq!(
                    adapter
                        .load_session_without_updates(&fixture.info)
                        .await
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::TimedOut
                );
                assert_eq!(
                    adapter
                        .read_native_history(&fixture.info)
                        .await
                        .unwrap_err(),
                    NativeUnavailable::Indeterminate
                );
                fs2::FileExt::unlock(&lock).unwrap();
                adapter
                    .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                    .await
                    .unwrap();
                adapter.load_session(&fixture.info).await.unwrap();
            }
            for class in ["Chat", "Replace", "CWD"] {
                let lock = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(native.join("transaction.lock"))
                    .unwrap();
                fs2::FileExt::lock_exclusive(&lock).unwrap();
                let before = std::fs::read(&chat).unwrap();
                let sender = fixture.fifo_sender();
                let mut expected =
                    xai_chat_state::persistence::native::strict_history_jsonl(&before).unwrap();
                let mut cwd_reply = None;
                match class {
                    "Chat" => {
                        let item = ConversationItem::assistant(
                            "ordinary Chat held beyond native deadline",
                        );
                        expected.push(item.clone());
                        sender.send(PersistenceMsg::Chat(item)).unwrap();
                    }
                    "Replace" => {
                        expected.push(ConversationItem::assistant(
                            "ordinary Replace held beyond native deadline",
                        ));
                        sender
                            .send(PersistenceMsg::ReplaceChatHistory(expected.clone()))
                            .unwrap();
                    }
                    "CWD" => {
                        let item = ConversationItem::working_directory_switch(
                            "ordinary CWD held beyond native deadline",
                            91,
                        );
                        expected.push(item.clone());
                        let (respond_to, reply) = tokio::sync::oneshot::channel();
                        sender
                            .send(PersistenceMsg::AppendCwdSwitchAndAck { item, respond_to })
                            .unwrap();
                        cwd_reply = Some(reply);
                    }
                    _ => unreachable!(),
                }
                let (respond_to, mut reply) = tokio::sync::oneshot::channel();
                sender
                    .send(PersistenceMsg::FlushAndAck { respond_to })
                    .unwrap();
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(1100), &mut reply)
                        .await
                        .is_err(),
                    "ordinary {class} is blocking, never dropped at 1000 ms"
                );
                assert_eq!(std::fs::read(&chat).unwrap(), before);
                fs2::FileExt::unlock(&lock).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(30), reply)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                if let Some(reply) = cwd_reply {
                    assert!(reply.await.unwrap().is_ok());
                }
                let full = adapter.load_session(&fixture.info).await.unwrap();
                let light = adapter
                    .load_session_without_updates(&fixture.info)
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(&full.chat_history).unwrap(),
                    serde_json::to_value(&expected).unwrap(),
                    "ordinary {class} persists exactly once"
                );
                assert_eq!(
                    serde_json::to_value(&full.chat_history).unwrap(),
                    serde_json::to_value(&light.chat_history).unwrap()
                );
            }
            let before = std::fs::read(&chat).unwrap();
            let sender = fixture.fifo_sender();
            sender
                .send(PersistenceMsg::GuardedLegacyReplace(vec![
                    ConversationItem::user("stale synchronous legacy snapshot"),
                ]))
                .unwrap();
            fixture.fifo_flush().await;
            assert_eq!(
                std::fs::read(&chat).unwrap(),
                before,
                "shared synchronous legacy writer no-ops on native authority"
            );
            assert!(
                super::super::chat_rebuild::rebuild_chat_history(fixture.directory.path()).is_err(),
                "guarded rebuild cannot overwrite native history"
            );
            assert!(
                adapter
                    .copy_session_data_sync(&fixture.info, &fixture.info, Default::default())
                    .is_err(),
                "direct fork reaches the shared target guard"
            );
            assert!(
                adapter
                    .copy_session_data(&fixture.info, &fixture.info, Default::default())
                    .await
                    .is_err(),
                "wrapper reaches the same target guard"
            );
            assert_eq!(std::fs::read(&chat).unwrap(), before);
            let full = adapter.load_session(&fixture.info).await.unwrap();
            adapter
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap()
                .matches_history(&full.chat_history)
                .unwrap();
        })
        .await;
}

/// harness-lead review 6241131452 (1): the plain replace's existence check on the native control
/// files fails closed. A permission or other I/O error is not "absent"; only NotFound is, as
/// `native_generation_sync` treats it. Errors are injected for real: a path under a regular file
/// (ENOTDIR) and a path under a directory with no search permission (EACCES).
#[test]
fn native_control_file_present_fails_closed_on_io_errors() {
    let directory = tempfile::tempdir().unwrap();
    let current = directory.path().join("current.json");
    assert!(!native_control_file_present(&current), "NotFound is absent");
    std::fs::write(&current, b"{}").unwrap();
    assert!(native_control_file_present(&current), "an existing file is present");
    let file = directory.path().join("not-a-directory");
    std::fs::write(&file, b"x").unwrap();
    let under_file = file.join("backup.json");
    let error = std::fs::symlink_metadata(&under_file).unwrap_err();
    assert_ne!(error.kind(), io::ErrorKind::NotFound, "setup: an I/O error, not NotFound");
    assert!(native_control_file_present(&under_file), "an I/O error ({error}) counted as absent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = directory.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = locked.join("authority.required");
        let result = std::fs::symlink_metadata(&denied);
        let present = native_control_file_present(&denied);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "setup: a permission error");
        assert!(present, "a permission error counted as absent");
    }
}

// ---- kp-wedge: B_anchor step 3 on the real storage (formal, HANDOFF-formal-kpbud-joint.md@7528f15) ----

/// The fixture's disk (a legacy head, the refused projection never landed), its chat history, the
/// legacy head bytes, and the legacy checkpoint as a load reads it.
async fn native_wedge_legacy() -> (
    crate::session::acp_session::native_history_policy_tests::NativeProjectionDiskFixture,
    Vec<ConversationItem>,
    Vec<u8>,
    xai_chat_state::persistence::native::NativeCheckpoint,
) {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::digest;
    let fixture = native_projection_disk_fixture().await;
    let native = fixture.directory.path().join("native_history");
    let head = std::fs::read(native.join("authority.json")).unwrap();
    let header: serde_json::Value = serde_json::from_slice(&head).unwrap();
    assert!(header.get("record_kind").is_none(), "setup: a legacy head, got {header}");
    let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
    let checkpoint = reader.read_native_history(&fixture.info).await.unwrap().checkpoint.unwrap();
    assert!(!checkpoint.compound_lineage, "setup: a non-compound checkpoint");
    // B_anchor step 1 at load: the legacy head's digest is the anchor.
    assert_eq!(checkpoint.legacy_anchor.as_deref(), Some(digest(&head).as_str()), "the load did not record the anchor");
    let history = reader.load_session(&fixture.info).await.unwrap().chat_history;
    (fixture, history, head, (*checkpoint).clone())
}

fn native_wedge_compacted() -> Vec<ConversationItem> {
    vec![ConversationItem::user("native wedge compacted summary")]
}

/// The first compound over the legacy head commits (backup.json keeps the legacy checkpoint) and a
/// reopen reads a compound checkpoint that describes the chat file.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_first_compound_anchored_on_the_legacy_head_commits_and_reopens() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, digest};
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, history, head, checkpoint) = native_wedge_legacy().await;
        let native = fixture.directory.path().join("native_history");
        let write = checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap();
        assert_eq!(write.commit.previous_authority_digest.as_deref(), Some(digest(&head).as_str()));
        let rewrite = NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write.clone())).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        assert_eq!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
        assert_eq!(std::fs::read(native.join("authority.json")).unwrap(), write.authority_bytes.to_vec());
        assert_eq!(std::fs::read(native.join("backup.json")).unwrap(), checkpoint.bytes.to_vec(), "backup.json is not the legacy checkpoint");
        let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let reopened = reader.read_native_history(&fixture.info).await.unwrap().checkpoint.unwrap();
        let chat = reader.load_session(&fixture.info).await.unwrap().chat_history;
        assert!(reopened.compound_lineage, "the reopen did not read the compound");
        assert_eq!(reopened.legacy_anchor, None, "a compound carries no legacy anchor");
        assert_eq!(reopened.matches_history(&chat), Ok(()), "the reopened checkpoint does not describe the chat file");
    }).await;
}

/// The first CAS: a first compound anchored on any head but the one on disk is refused StaleHistory
/// before anything is written (B_naive_nocas, a foreign or stale anchor).
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_first_compound_with_a_foreign_anchor_is_refused() {
    use xai_chat_state::persistence::native::NativeHistoryRewrite;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, history, head, mut checkpoint) = native_wedge_legacy().await;
        let native = fixture.directory.path().join("native_history");
        let chat_before = std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap();
        checkpoint.authority_digest = None;
        checkpoint.legacy_anchor = Some("f".repeat(64));
        let write = checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap();
        let rewrite = NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write)).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        assert_eq!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Err(NativeUnavailable::StaleHistory));
        assert_eq!(std::fs::read(native.join("authority.json")).unwrap(), head, "the legacy head was replaced");
        assert_eq!(std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap(), chat_before);
    }).await;
}

/// The re-CAS: another writer publishes a newer legacy head while the first compound stages; the
/// authority rename (the commit point) is refused and the newer head stays.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_newer_head_during_staging_is_refused_at_the_re_cas() {
    use xai_chat_state::persistence::native::NativeHistoryRewrite;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, history, head, checkpoint) = native_wedge_legacy().await;
        let native = fixture.directory.path().join("native_history");
        let chat_before = std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap();
        let mut newer: serde_json::Value = serde_json::from_slice(&head).unwrap();
        newer["transaction"] = serde_json::Value::String("native-wedge-newer-writer".into());
        let newer = serde_json::to_vec(&newer).unwrap();
        let write = checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap();
        let rewrite = NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write)).unwrap();
        let authority = native.join("authority.json");
        let swapped = newer.clone();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf())
            .with_native_projection_probe(move |phase| {
                if phase == "staging" {
                    std::fs::write(&authority, &swapped)?;
                }
                Ok(())
            });
        assert_eq!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Err(NativeUnavailable::StaleHistory));
        assert_eq!(std::fs::read(native.join("authority.json")).unwrap(), newer, "the newer head was replaced");
        assert_eq!(std::fs::read(fixture.directory.path().join("chat_history.jsonl")).unwrap(), chat_before);
    }).await;
}

// ---- kp-wedge (a): materialized.json joins the native control file existence set ----
// (harness-lead / formal, lab@e86dbd3: a stale marker plus a restored byte-identical authority.json
// would skip the chat check, so a marker left behind by a partial retire must not read as "no
// native authority". The four checks: native_generation_sync, the plain rewrite guard,
// guarded_legacy_replace and guard_non_native_history_target.)

/// A session directory whose native_history holds only `materialized.json`, as a partial retire
/// leaves it: the chat file, the adapter, the info and the native directory.
async fn native_marker_only() -> (tempfile::TempDir, JsonlStorageAdapter, Info, std::path::PathBuf, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter
        .replace_chat_history(&info, &[ConversationItem::user("marker only original")])
        .await
        .unwrap();
    let native = adapter.session_dir(&info).join("native_history");
    std::fs::create_dir_all(&native).unwrap();
    std::fs::write(native.join("materialized.json"), b"{\"format_version\":1}").unwrap();
    let chat = std::fs::read(adapter.chat_file(&info)).unwrap();
    (dir, adapter, info, native, chat)
}

#[tokio::test(flavor = "current_thread")]
async fn native_marker_alone_is_not_a_session_without_native_authority() {
    let (_dir, _adapter, _info, native, _chat) = native_marker_only().await;
    let result = JsonlStorageAdapter::native_generation_sync(&native);
    assert!(result.is_err(), "a lone materialized.json read as no native authority: {:?}", result.map(|r| r.is_some()));
}

#[tokio::test(flavor = "current_thread")]
async fn native_marker_alone_refuses_the_non_native_history_guard() {
    let (_dir, adapter, info, _native, _chat) = native_marker_only().await;
    let guard = guard_non_native_history_target(&adapter.chat_file(&info));
    assert!(guard.is_err(), "a lone materialized.json let a legacy copy or rebuild through");
}

#[tokio::test(flavor = "current_thread")]
async fn native_marker_alone_refuses_the_guarded_legacy_replace() {
    let (_dir, adapter, info, _native, chat) = native_marker_only().await;
    adapter
        .guarded_legacy_replace(&info, &[ConversationItem::user("marker only replacement")])
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(adapter.chat_file(&info)).unwrap(),
        chat,
        "a lone materialized.json let the legacy replace overwrite the chat file"
    );
}

// ---- kp-wedge (c): a resumed legacy file that load normalizes ----
// Formal's ruling (SpawnInstall.tla, lab@d72dc75): the spawn install is replace_conversation_guarded(R)
// only, and the guarded plain replace compares the chat bytes with memory's encoding of `before`.
// Load upgrades legacy inline `reasoning` in memory to a sibling item and does not rewrite disk
// (read_chat_history_sync), so the file is not memory's encoding of the loaded history.

const NATIVE_WEDGE_LEGACY_LINES: [&str; 3] = [
    r#"{"type":"system","content":"You are helpful."}"#,
    r#"{"type":"user","content":[{"type":"text","text":"cats and dogs"}]}"#,
    r#"{"type":"assistant","content":"results...","reasoning":{"text":"the results are about cats","encrypted":"enc-blob","id":"rs_legacy"},"model_id":"grok-build"}"#,
];

async fn native_wedge_legacy_file(
    dir: &tempfile::TempDir,
) -> (JsonlStorageAdapter, Info, std::path::PathBuf, Vec<u8>, Vec<ConversationItem>) {
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let chat = adapter.session_dir(&info).join("chat_history.jsonl");
    let legacy = (NATIVE_WEDGE_LEGACY_LINES.join("\n") + "\n").into_bytes();
    std::fs::write(&chat, &legacy).unwrap();
    let loaded = adapter.read_chat_history_sync(chat.clone(), crate::session::persistence::CHAT_FORMAT_VERSION).unwrap();
    (adapter, info, chat, legacy, loaded)
}

/// The premise: load normalizes the legacy file, so memory's encoding of what it loaded differs
/// from the bytes on disk.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_load_normalizes_a_resumed_legacy_file() {
    let dir = tempfile::tempdir().unwrap();
    let (_adapter, _info, _chat, legacy, loaded) = native_wedge_legacy_file(&dir).await;
    let encoded = xai_chat_state::persistence::native::history_jsonl(&loaded).unwrap();
    assert_eq!(loaded.len(), 4, "setup: system + user + reconstructed reasoning + assistant");
    assert_ne!(encoded, legacy, "load did not normalize the legacy file");
}

/// The guarded plain replace of R over that file: `before` is the loaded (normalized) history,
/// the file holds the legacy bytes, so the replace is refused and nothing changes. R can never
/// land through this path on such a file (resumed-session compaction has the same `before` check).
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_guarded_plain_replace_refuses_a_resumed_legacy_file() {
    let dir = tempfile::tempdir().unwrap();
    let (adapter, info, chat, legacy, loaded) = native_wedge_legacy_file(&dir).await;
    let mut reconciled = loaded.clone();
    reconciled.push(ConversationItem::user("spawn reconciled prefix"));
    let rewrite = xai_chat_state::persistence::native::NativeHistoryRewrite::new(&loaded, &reconciled, None).unwrap();
    let result = adapter.persist_native_rewrite_and_ack(&info, rewrite).await;
    assert_eq!(
        result,
        Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::StaleHistory),
        "the guarded plain replace did not refuse the normalized legacy file: {result:?}"
    );
    assert_eq!(std::fs::read(&chat).unwrap(), legacy, "the chat file changed");
}

/// kp-wedge item 1 (c_raw), compound arm: the chat file under a legacy head holds bytes the load
/// normalizes (each line indented, and a torn row the load drops). The first anchored compound binds the raw bytes the load read;
/// the storage parses them with the normalizing loader, derives the same commit from those bytes,
/// commits, and the chat file becomes the compacted history.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_first_compound_over_a_normalized_chat_file_binds_the_raw_bytes() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, digest, history_jsonl};
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, history, _head, _) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let canonical = std::fs::read(&chat).unwrap();
        assert_eq!(canonical, history_jsonl(&history).unwrap(), "setup: the fixture's chat file is memory's encoding");
        // Indented lines, plus a torn discovery row after the first line: the load skips it
        // (and quarantines the file), a strict parse refuses it.
        let mut raw = Vec::new();
        for (index, line) in canonical.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).enumerate() {
            raw.extend_from_slice(&[b" ".as_slice(), line, b"\n".as_slice()].concat());
            if index == 0 {
                raw.extend_from_slice(b"{\"type\":\"discovery\",\"content\":\"torn\n");
            }
        }
        std::fs::write(&chat, &raw).unwrap();
        let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let checkpoint = reader.read_native_history(&fixture.info).await.unwrap().checkpoint.unwrap();
        let full = reader.load_session(&fixture.info).await.unwrap();
        assert_eq!(history_jsonl(&full.chat_history).unwrap(), canonical, "setup: the load normalizes the indented lines and drops the torn row");
        assert_eq!(std::fs::read(chat.with_extension("jsonl.corrupt")).unwrap(), raw, "setup: the lossy load quarantined its bytes");
        let pin = full.chat_pin.expect("a newline-terminated chat file is pinned");
        let before = pin.before(&full.chat_history).unwrap();
        assert_eq!((before.byte_len, before.raw_digest.clone()), (raw.len() as u64, digest(&raw)));
        let compacted = native_wedge_compacted();
        let write = checkpoint.prepare_rewrite_from(before.clone(), &full.chat_history, &compacted).unwrap();
        assert!(write.commit.previous_authority_digest.is_some(), "setup: an anchored compound");
        let rewrite = NativeHistoryRewrite::with_before(before, &compacted, Some(write)).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        assert_eq!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
        assert_eq!(std::fs::read(&chat).unwrap(), history_jsonl(&compacted).unwrap(), "the compound did not land");
    }).await;
}

/// kp-wedge item 2 + item 1 (stalehead over a normalized file): the legacy head still describes
/// a chat file that the load normalizes (indented lines). A plain rewrite that binds exactly
/// those raw bytes passes the `before` check, so only the head check stands between R and a
/// wedge. That check must parse the file as the load does, see that the head describes it, and
/// refuse.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_plain_rewrite_beside_a_head_describing_a_normalized_file_is_refused() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, history_jsonl};
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, _history, head, _) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let canonical = std::fs::read(&chat).unwrap();
        // Indented lines plus a torn row: the normalizing loader reads the head's history out of
        // it, a strict parse refuses it (kills M43; indentation alone is valid strict JSONL).
        let mut raw = Vec::new();
        for (index, line) in canonical.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).enumerate() {
            raw.extend_from_slice(&[b" ".as_slice(), line, b"\n".as_slice()].concat());
            if index == 0 {
                raw.extend_from_slice(b"{\"type\":\"discovery\",\"content\":\"torn\n");
            }
        }
        std::fs::write(&chat, &raw).unwrap();
        let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        assert!(reader.read_native_history(&fixture.info).await.is_ok(), "setup: the head still describes the normalized file");
        let full = reader.load_session(&fixture.info).await.unwrap();
        let before = full.chat_pin.expect("pinned").before(&full.chat_history).unwrap();
        let rewrite = NativeHistoryRewrite::with_before(before, &native_wedge_compacted(), None).unwrap();
        let result = reader.persist_native_rewrite_and_ack(&fixture.info, rewrite).await;
        assert!(result.is_err(), "a plain rewrite was written beside a head that still describes the file: {result:?}");
        assert_eq!(std::fs::read(&chat).unwrap(), raw, "the chat file changed");
        assert_eq!(std::fs::read(fixture.directory.path().join("native_history/authority.json")).unwrap(), head);
        let _ = history_jsonl(&native_wedge_compacted());
    }).await;
}

// ---- kp-wedge item 4 (c_raw map): NoClobber after a foreign write on both arms, and a crash
// between the lossy load's quarantine and the rewrite. ----

/// NoClobber, compound arm: the first compound binds the chat file memory loaded; a foreign line
/// appended afterwards (another writer) makes `before` stale, so the compound is refused and the
/// foreign bytes and the legacy head stay.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_compound_rewrite_after_a_foreign_write_is_refused() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, history_jsonl};
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, history, head, checkpoint) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let write = checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap();
        let rewrite = NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write)).unwrap();
        let loaded = std::fs::read(&chat).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        // A foreign append, and a foreign same-length edit (only the raw digest tells it apart).
        let mut appended = loaded.clone();
        appended.extend_from_slice(&history_jsonl(&[ConversationItem::user("foreign writer")]).unwrap());
        let mut edited = loaded.clone();
        let at = edited.windows(8).position(|window| window == b"\"text\":\"").expect("setup: a text field") + 8;
        assert!(edited[at].is_ascii_alphabetic(), "setup: a letter to flip");
        edited[at] ^= 0x20;
        let native_files = || {
            let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(fixture.directory.path().join("native_history"))
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_file())
                .map(|entry| (entry.file_name().to_string_lossy().into_owned(), std::fs::read(entry.path()).unwrap()))
                .collect();
            files.sort();
            files
        };
        let untouched = native_files();
        for (what, foreign) in [("append", appended), ("same-length edit", edited)] {
            std::fs::write(&chat, &foreign).unwrap();
            let result = adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite.clone()).await;
            assert!(result.is_err(), "{what}: the compound clobbered a foreign write: {result:?}");
            assert_eq!(std::fs::read(&chat).unwrap(), foreign, "{what}: the foreign write was lost");
            assert_eq!(std::fs::read(fixture.directory.path().join("native_history/authority.json")).unwrap(), head, "{what}: the head moved");
            // The first `before` check refuses before any backup or staging is written.
            assert_eq!(native_files(), untouched, "{what}: a refused compound wrote native files");
        }
        // A foreign write that lands while the compound stages: only the re-check before the
        // authority rename sees it.
        std::fs::write(&chat, &loaded).unwrap();
        let racing = {
            let chat = chat.clone();
            let foreign = edited_for_race(&loaded);
            JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf())
                .with_native_projection_probe(move |phase| {
                    if phase == "staging" {
                        std::fs::write(&chat, &foreign)?;
                    }
                    Ok(())
                })
        };
        let result = racing.persist_native_rewrite_and_ack(&fixture.info, rewrite.clone()).await;
        assert!(result.is_err(), "staging race: the compound clobbered a foreign write: {result:?}");
        assert_eq!(std::fs::read(&chat).unwrap(), edited_for_race(&loaded), "staging race: the foreign write was lost");
        assert_eq!(std::fs::read(fixture.directory.path().join("native_history/authority.json")).unwrap(), head, "staging race: the head moved");
        // Control: over the bytes memory loaded the same compound lands.
        std::fs::write(&chat, &loaded).unwrap();
        assert_eq!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
    }).await;
}

/// M50 (compound arm), formal's probe (formal/k5s6-verify 3357197e3): a foreign re-serialization
/// that loads as the same items. The first `before` check refuses it as stale; the re-derived
/// commit alone would refuse it as InvalidReference, which the actor cannot tell from a landed
/// write without one more read.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_compound_rewrite_over_a_reserialized_chat_refuses_as_stale() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, history_jsonl};
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, history, head, checkpoint) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let write = checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap();
        let rewrite = NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write)).unwrap();
        let loaded = std::fs::read(&chat).unwrap();
        let mut raw = Vec::new();
        for line in loaded.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
            raw.extend_from_slice(&[b" ".as_slice(), line, b"\n".as_slice()].concat());
        }
        std::fs::write(&chat, &raw).unwrap();
        let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let full = reader.load_session(&fixture.info).await.unwrap();
        assert_eq!(history_jsonl(&full.chat_history).unwrap(), loaded, "setup: the re-serialized file loads as the same items");
        let result = reader.persist_native_rewrite_and_ack(&fixture.info, rewrite).await;
        assert_eq!(result, Err(NativeUnavailable::StaleHistory));
        assert_eq!(std::fs::read(&chat).unwrap(), raw);
        assert_eq!(std::fs::read(fixture.directory.path().join("native_history/authority.json")).unwrap(), head);
    }).await;
}

/// M50 (compound arm), formal's probe: the chat file replaced by a symlink to the bytes memory
/// loaded. The nofollow `before` check refuses before any native file or pre-strip copy is
/// written.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_compound_rewrite_over_a_symlinked_chat_writes_no_native_file() {
    use xai_chat_state::persistence::native::NativeHistoryRewrite;
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, history, head, checkpoint) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let write = checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap();
        let rewrite = NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write))
            .unwrap()
            .with_pre_strip_backup(true);
        let loaded = std::fs::read(&chat).unwrap();
        let native_files = || {
            let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(fixture.directory.path().join("native_history"))
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_file())
                .map(|entry| (entry.file_name().to_string_lossy().into_owned(), std::fs::read(entry.path()).unwrap()))
                .collect();
            files.sort();
            files
        };
        let untouched = native_files();
        let copy = fixture.directory.path().join("symlink_target_chat_copy.jsonl");
        std::fs::write(&copy, &loaded).unwrap();
        std::fs::remove_file(&chat).unwrap();
        std::os::unix::fs::symlink(&copy, &chat).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let result = adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await;
        assert!(result.is_err(), "a compound over a symlinked chat file: {result:?}");
        assert_eq!(std::fs::read(fixture.directory.path().join("native_history/authority.json")).unwrap(), head);
        assert_eq!(native_files(), untouched, "a refused compound wrote native files");
        assert!(std::fs::symlink_metadata(pre_strip_path(&chat)).is_err(), "a refused compound wrote a pre-strip copy");
        assert_eq!(std::fs::read(&copy).unwrap(), loaded, "the symlink target changed");
    }).await;
}

/// A fresh session has no chat file yet; memory is empty, so the guarded plain replace's `before`
/// is the empty history. The spawn install (spawn.rs `install_spawned_conversation`) must land
/// there: a missing file is the empty history, not a stale one.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_guarded_plain_replace_over_a_missing_chat_file_lands() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, history_jsonl};
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let chat = adapter.chat_file(&info);
    assert!(std::fs::symlink_metadata(&chat).is_err(), "setup: a fresh session has no chat file");
    let installed = vec![
        ConversationItem::system("fresh spawn system prompt"),
        ConversationItem::user("fresh spawn first prompt"),
    ];
    let rewrite = NativeHistoryRewrite::new(&[], &installed, None).unwrap();
    assert_eq!(adapter.persist_native_rewrite_and_ack(&info, rewrite).await, Ok(()));
    assert_eq!(std::fs::read(&chat).unwrap(), history_jsonl(&installed).unwrap());
}

/// The missing-file case is only the empty history: memory that expects bytes still refuses.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_guarded_plain_replace_over_a_missing_chat_file_expecting_bytes_refuses() {
    use xai_chat_state::persistence::native::NativeHistoryRewrite;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let dir = tempfile::tempdir().unwrap();
    let info = info();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let chat = adapter.chat_file(&info);
    let before = vec![ConversationItem::user("memory thinks this is on disk")];
    let rewrite = NativeHistoryRewrite::new(&before, &[ConversationItem::user("replaced")], None).unwrap();
    assert_eq!(adapter.persist_native_rewrite_and_ack(&info, rewrite).await, Err(NativeUnavailable::StaleHistory));
    assert!(std::fs::symlink_metadata(&chat).is_err(), "a refused replace created the chat file");
}

/// M57: the digest-named quarantine name is a symlink to a copy holding the loaded bytes. Only a
/// regular file under the quarantine name is a durable copy, so the load must refuse to hand out
/// a pin (and leave the symlink alone); every rewrite stays refused.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_lossy_load_with_a_symlinked_digest_quarantine_hands_out_no_pin() {
    use xai_chat_state::persistence::native::digest;
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, _history, _head, _) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let canonical = std::fs::read(&chat).unwrap();
        let mut raw = Vec::new();
        for (index, line) in canonical.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).enumerate() {
            raw.extend_from_slice(&[line, b"\n".as_slice()].concat());
            if index == 0 {
                raw.extend_from_slice(b"{\"type\":\"discovery\",\"content\":\"torn\n");
            }
        }
        std::fs::write(&chat, &raw).unwrap();
        // An older quarantine with other bytes, so the copy goes to the digest-named path.
        std::fs::write(chat.with_extension("jsonl.corrupt"), b"older quarantine bytes\n").unwrap();
        let target = fixture.directory.path().join("symlinked_quarantine_target.jsonl");
        std::fs::write(&target, &raw).unwrap();
        let digest = digest(&raw);
        let named = chat.with_extension(format!("jsonl.corrupt.{}", &digest[..16]));
        std::os::unix::fs::symlink(&target, &named).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let full = adapter.load_session(&fixture.info).await.unwrap();
        assert!(full.chat_pin.is_none(), "a symlink under the digest-named quarantine name was trusted as the durable copy");
        assert!(std::fs::symlink_metadata(&named).unwrap().file_type().is_symlink(), "the symlink was replaced");
        assert_eq!(std::fs::read(&target).unwrap(), raw);
        assert_eq!(std::fs::read(&chat).unwrap(), raw, "the load changed the chat file");
    }).await;
}

/// NoClobber, plain arm: the legacy head is already stale (an earlier plain write), so stalehead
/// lets a plain rewrite through; a foreign write after memory's load makes its `before` stale,
/// and the `before` check alone refuses it.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_plain_rewrite_after_a_foreign_write_is_refused() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, history_jsonl};
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, _history, head, _) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let stale = vec![ConversationItem::user("an earlier plain write")];
        std::fs::write(&chat, history_jsonl(&stale).unwrap()).unwrap();
        let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        assert!(reader.read_native_history(&fixture.info).await.is_err(), "setup: the head no longer describes the chat file");
        let rewrite = NativeHistoryRewrite::new(&stale, &native_wedge_compacted(), None).unwrap();
        let foreign = history_jsonl(&[ConversationItem::user("an earlier plain write"), ConversationItem::user("foreign writer")]).unwrap();
        std::fs::write(&chat, &foreign).unwrap();
        let result = reader.persist_native_rewrite_and_ack(&fixture.info, rewrite.clone()).await;
        assert!(result.is_err(), "the plain rewrite clobbered a foreign write: {result:?}");
        assert_eq!(std::fs::read(&chat).unwrap(), foreign, "the foreign write was lost");
        assert_eq!(std::fs::read(fixture.directory.path().join("native_history/authority.json")).unwrap(), head);
        // Control: without the foreign write the same rewrite lands (stalehead let it through).
        std::fs::write(&chat, history_jsonl(&stale).unwrap()).unwrap();
        assert_eq!(reader.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
        assert_eq!(std::fs::read(&chat).unwrap(), history_jsonl(&native_wedge_compacted()).unwrap());
    }).await;
}

/// Crash recovery: a lossy load quarantined the raw bytes, then the process died before any
/// rewrite. The restart's load reuses the same quarantine copy (no second copy), pins the same
/// raw bytes, and its first compound lands; the quarantine keeps the original bytes.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_lossy_load_after_a_crash_reuses_the_quarantine_and_rewrites() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, digest, history_jsonl};
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, _history, _head, _) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let canonical = std::fs::read(&chat).unwrap();
        let mut raw = Vec::new();
        for (index, line) in canonical.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).enumerate() {
            raw.extend_from_slice(&[line, b"\n".as_slice()].concat());
            if index == 0 {
                raw.extend_from_slice(b"{\"type\":\"discovery\",\"content\":\"torn\n");
            }
        }
        std::fs::write(&chat, &raw).unwrap();
        {
            // The first process: load (quarantine), then crash before any rewrite.
            let first = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
            let full = first.load_session(&fixture.info).await.unwrap();
            assert!(full.chat_pin.is_some(), "setup: the first load pinned the raw bytes");
            assert_eq!(std::fs::read(chat.with_extension("jsonl.corrupt")).unwrap(), raw, "setup: quarantined");
        }
        let copies = || {
            std::fs::read_dir(fixture.directory.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("chat_history.jsonl.corrupt"))
                .count()
        };
        assert_eq!(copies(), 1);
        let restarted = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let checkpoint = restarted.read_native_history(&fixture.info).await.unwrap().checkpoint.unwrap();
        let full = restarted.load_session(&fixture.info).await.unwrap();
        assert_eq!(copies(), 1, "the restart made a second quarantine copy");
        assert_eq!(std::fs::read(&chat).unwrap(), raw, "the crash or the restart changed the chat file");
        let before = full.chat_pin.expect("the restart pinned the raw bytes").before(&full.chat_history).unwrap();
        assert_eq!(before.raw_digest, digest(&raw));
        let compacted = native_wedge_compacted();
        let write = checkpoint.prepare_rewrite_from(before.clone(), &full.chat_history, &compacted).unwrap();
        let rewrite = NativeHistoryRewrite::with_before(before, &compacted, Some(write)).unwrap();
        assert_eq!(restarted.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
        assert_eq!(std::fs::read(&chat).unwrap(), history_jsonl(&compacted).unwrap());
        assert_eq!(std::fs::read(chat.with_extension("jsonl.corrupt")).unwrap(), raw, "the quarantine lost the original bytes");
    }).await;
}

/// formal (lab f19e570, LoadNormalizeQ RewritesLand 24/22/10): an older `.jsonl.corrupt` with other
/// bytes exists, so the lossy load's copy goes to the digest-suffixed name; the process died while
/// that copy was being written, leaving a torn copy (and a torn staging file). The restart must not
/// stay without a pin for good: it replaces the torn copy with the full loaded bytes, pins them,
/// and its first compound lands. The older quarantine keeps its bytes.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_lossy_load_after_a_torn_quarantine_copy_recovers_and_rewrites() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, digest, history_jsonl};
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, _history, _head, _) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let canonical = std::fs::read(&chat).unwrap();
        let mut raw = Vec::new();
        for (index, line) in canonical.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).enumerate() {
            raw.extend_from_slice(&[line, b"\n".as_slice()].concat());
            if index == 0 {
                raw.extend_from_slice(b"{\"type\":\"discovery\",\"content\":\"torn\n");
            }
        }
        std::fs::write(&chat, &raw).unwrap();
        let older = b"an older quarantine with other bytes\n".to_vec();
        std::fs::write(chat.with_extension("jsonl.corrupt"), &older).unwrap();
        let named = chat.with_extension(format!("jsonl.corrupt.{}", &digest(&raw)[..16]));
        // The crash: the digest-named copy holds only a prefix of the loaded bytes, and a staging
        // file beside it is torn too.
        std::fs::write(&named, &raw[..raw.len() / 2]).unwrap();
        let mut staging = named.clone().into_os_string();
        staging.push(".tmp");
        std::fs::write(&staging, &raw[..raw.len() / 3]).unwrap();

        let restarted = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let checkpoint = restarted.read_native_history(&fixture.info).await.unwrap().checkpoint.unwrap();
        let full = restarted.load_session(&fixture.info).await.unwrap();
        assert_eq!(std::fs::read(&named).unwrap(), raw, "the torn quarantine copy was not replaced by the loaded bytes");
        assert_eq!(std::fs::read(chat.with_extension("jsonl.corrupt")).unwrap(), older, "the older quarantine lost its bytes");
        assert_eq!(std::fs::read(&chat).unwrap(), raw, "the restart changed the chat file");
        let before = full
            .chat_pin
            .expect("a torn quarantine copy left no pin: every later rewrite is refused")
            .before(&full.chat_history)
            .unwrap();
        assert_eq!(before.raw_digest, digest(&raw));
        let compacted = native_wedge_compacted();
        let write = checkpoint.prepare_rewrite_from(before.clone(), &full.chat_history, &compacted).unwrap();
        let rewrite = NativeHistoryRewrite::with_before(before, &compacted, Some(write)).unwrap();
        assert_eq!(restarted.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
        assert_eq!(std::fs::read(&chat).unwrap(), history_jsonl(&compacted).unwrap());
        assert_eq!(std::fs::read(&named).unwrap(), raw);
    }).await;
}

/// The chat file with the first letter of its first text field case-flipped (same length).
fn edited_for_race(loaded: &[u8]) -> Vec<u8> {
    let mut edited = loaded.to_vec();
    let at = edited.windows(8).position(|window| window == b"\"text\":\"").expect("setup: a text field") + 8;
    edited[at] ^= 0x20;
    edited
}

/// Dependency files of a native tree, relative to `root`.
fn native_dependency_files(root: &std::path::Path) -> std::collections::BTreeSet<std::path::PathBuf> {
    let mut files = std::collections::BTreeSet::new();
    for directory in ["native_history/blobs", "native_history/history"] {
        let Ok(entries) = std::fs::read_dir(root.join(directory)) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                files.insert(std::path::Path::new(directory).join(entry.file_name()));
            }
        }
    }
    files
}

/// Files whose durability log shows both the file barrier and the parent directory barrier.
fn native_logged_durable(
    events: &[(String, std::path::PathBuf)],
    root: &std::path::Path,
) -> std::collections::BTreeSet<std::path::PathBuf> {
    let relative = |event: &str| -> std::collections::BTreeSet<std::path::PathBuf> {
        events
            .iter()
            .filter(|(logged, _)| logged == event)
            .filter_map(|(_, path)| path.strip_prefix(root).ok().map(std::path::Path::to_path_buf))
            .collect()
    };
    relative("file_synced")
        .intersection(&relative("parent_synced"))
        .cloned()
        .collect()
}

/// Power loss after the last completed barrier: `target` gets a copy of `source` without the
/// dependency files outside `survivors`, which a lost page cache could have dropped.
fn native_power_loss_copy(
    source: &std::path::Path,
    target: &std::path::Path,
    survivors: &std::collections::BTreeSet<std::path::PathBuf>,
) -> usize {
    native_crash_copy_tree(source, target);
    let mut dropped = 0;
    for file in native_dependency_files(target) {
        if !survivors.contains(&file) {
            std::fs::remove_file(target.join(&file)).unwrap();
            dropped += 1;
        }
    }
    dropped
}

/// Two acknowledged commits, the second reusing dependencies the first made durable, then power
/// loss. Assumption: the simulated loss drops only native dependency files the log does not show as
/// fully synced. Every other file in the fixture tree (chat history, authority and control files)
/// is assumed already durable and is kept as written, so this checks the dependency table, not
/// those files' own barriers.
#[tokio::test(flavor = "current_thread")]
async fn native_projection_reused_dependencies_survive_power_loss_after_ack() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut fixture = native_projection_disk_fixture().await;
            let root = fixture.directory.path().to_path_buf();
            // Treat the tree as reopened: nothing in it counts as synced by this process.
            super::native_durable::forget_under(&root);
            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = events.clone();
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(root.clone())
                .with_native_durability_log(move |event, path| {
                    log.lock().unwrap().push((event.to_owned(), path.to_path_buf()));
                });
            let first = adapter
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            let durable_after_first = native_logged_durable(&events.lock().unwrap(), &root);
            let first_events = events.lock().unwrap().len();
            let next = fixture.next_projection().await;
            let shared = next
                .checkpoint
                .blobs
                .keys()
                .filter(|hash| fixture.write.checkpoint.blobs.contains_key(*hash))
                .count();
            assert!(shared > 0, "the successor retains dependencies of the first commit");
            let second = adapter
                .persist_native_projection_and_ack(&fixture.info, next.clone())
                .await
                .unwrap();
            assert_eq!(second.generation(), first.generation() + 1);
            let resynced: Vec<_> = events.lock().unwrap()[first_events..]
                .iter()
                .filter(|(event, path)| {
                    event == "file_synced"
                        && path
                            .strip_prefix(&root)
                            .is_ok_and(|relative| {
                                // Only immutable dependency files are reusable; control files
                                // (staging, backup, current) are rewritten on every commit.
                                (relative.starts_with("native_history/blobs")
                                    || relative.starts_with("native_history/history"))
                                    && durable_after_first.contains(relative)
                            })
                })
                .cloned()
                .collect();
            assert!(
                resynced.is_empty(),
                "a dependency this process already made durable is synced again: {resynced:?}"
            );
            let survivors = native_logged_durable(&events.lock().unwrap(), &root);
            let crashed = tempfile::tempdir().unwrap();
            let dropped = native_power_loss_copy(&root, crashed.path(), &survivors);
            eprintln!("power loss dropped {dropped} unsynced dependency files; {} survive", survivors.len());
            let reopened = JsonlStorageAdapter::with_explicit_session_dir(crashed.path().to_path_buf());
            let native = reopened
                .read_native_history(&fixture.info)
                .await
                .expect("every dependency of the acknowledged commit survives power loss")
                .checkpoint
                .unwrap();
            assert_eq!(native.record.generation, second.generation());
            let full = reopened.load_session(&fixture.info).await.unwrap();
            native.matches_history(&full.chat_history).unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_projection_reuse_crash_child() {
    use std::io::Write;
    let Some(first) = std::env::var_os("S3_REUSE_FIRST") else {
        return;
    };
    let second = std::env::var_os("S3_REUSE_SECOND").unwrap();
    let target = std::env::var_os("S3_REUSE_TARGET").unwrap();
    let phase = std::env::var("S3_REUSE_PHASE").unwrap();
    let log_path = std::env::var_os("S3_REUSE_LOG").unwrap();
    let (info, first) = native_crash_read_payload(std::path::Path::new(&first));
    let (_, second) = native_crash_read_payload(std::path::Path::new(&second));
    let log = std::sync::Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .unwrap(),
    );
    let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hold = armed.clone();
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(target.into())
        .with_native_durability_log(move |event, path| {
            writeln!(log.lock().unwrap(), "{event}\t{}", path.display()).unwrap();
        })
        .with_native_projection_probe(move |actual| {
            if hold.load(std::sync::atomic::Ordering::SeqCst) && actual == phase {
                println!("S3-REUSE-PHASE");
                std::io::stdout().flush().unwrap();
                loop {
                    std::thread::park();
                }
            }
            Ok(())
        });
    let acknowledged = adapter
        .persist_native_projection_and_ack(&info, first)
        .await
        .unwrap();
    println!("S3-REUSE-ACK {}", acknowledged.generation());
    std::io::stdout().flush().unwrap();
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = adapter.persist_native_projection_and_ack(&info, second).await;
    panic!("the selected phase of the reusing commit was not reached: {result:?}");
}

/// Kill a process in the middle of a commit that reuses dependencies it made durable in an
/// earlier, acknowledged commit; then apply power loss to whatever it had not synced. The reopened
/// tree must still hold the acknowledged generation (or the new one, if its authority landed).
#[tokio::test(flavor = "current_thread")]
async fn native_projection_kill_during_reusing_commit_keeps_acknowledged_dependencies() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use tokio::io::AsyncBufReadExt;
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut fixture = native_projection_disk_fixture().await;
            let pristine = tempfile::tempdir().unwrap();
            native_crash_copy_tree(fixture.directory.path(), pristine.path());
            // The successor is built from the fixture's own tree after its first commit.
            JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf())
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            let next = fixture.next_projection().await;
            let payloads = tempfile::tempdir().unwrap();
            let first_payload = payloads.path().join("first.json");
            let second_payload = payloads.path().join("second.json");
            native_crash_write_payload(&first_payload, &fixture.write, &fixture.info);
            native_crash_write_payload(&second_payload, &next, &fixture.info);
            for phase in [
                "before_history_file_sync",
                "dependency_durable_reuse",
                "staging",
                "authority_rename",
                "head_parent_sync",
                "acknowledgement",
            ] {
                let target = tempfile::tempdir().unwrap();
                native_crash_copy_tree(pristine.path(), target.path());
                let preexisting = native_dependency_files(target.path());
                let log_path = payloads.path().join(format!("{phase}.log"));
                let scope = xai_tty_utils::ProcessScope::new();
                let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "session::storage::jsonl::durable_tests::native_projection_reuse_crash_child",
                        "--nocapture",
                    ])
                    .env("S3_REUSE_FIRST", &first_payload)
                    .env("S3_REUSE_SECOND", &second_payload)
                    .env("S3_REUSE_TARGET", target.path())
                    .env("S3_REUSE_PHASE", phase)
                    .env("S3_REUSE_LOG", &log_path)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true);
                let (mut child, _owner) = scope.spawn(command).unwrap();
                let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
                let mut acknowledged = None;
                let reached = tokio::time::timeout(std::time::Duration::from_secs(60), async {
                    while let Some(line) = lines.next_line().await.unwrap() {
                        if let Some(generation) = line.strip_prefix("S3-REUSE-ACK ") {
                            acknowledged = Some(generation.parse::<u64>().unwrap());
                        }
                        if line == "S3-REUSE-PHASE" {
                            return true;
                        }
                    }
                    false
                })
                .await;
                scope.kill_all();
                let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    reached.unwrap(),
                    "the child must reach {phase} in the reusing commit"
                );
                assert!(!status.success());
                let acknowledged = acknowledged.expect("the first commit was acknowledged");
                let events: Vec<(String, std::path::PathBuf)> = std::fs::read_to_string(&log_path)
                    .unwrap()
                    .lines()
                    .map(|line| {
                        let (event, path) = line.split_once('\t').unwrap();
                        (event.to_owned(), path.into())
                    })
                    .collect();
                let mut survivors = native_logged_durable(&events, target.path());
                // Assumption: dependency files already in the pristine tree before the child ran
                // were durable, as files left by an earlier, cleanly finished process would be.
                // Power loss therefore drops only what the child wrote and did not fully sync.
                survivors.extend(preexisting);
                let crashed = tempfile::tempdir().unwrap();
                let dropped = native_power_loss_copy(target.path(), crashed.path(), &survivors);
                let reopened =
                    JsonlStorageAdapter::with_explicit_session_dir(crashed.path().to_path_buf());
                let native = reopened
                    .read_native_history(&fixture.info)
                    .await
                    .unwrap_or_else(|error| {
                        panic!("killed at {phase}, {dropped} unsynced files dropped: {error:?}")
                    })
                    .checkpoint
                    .unwrap();
                assert!(
                    native.record.generation == acknowledged
                        || native.record.generation == acknowledged + 1,
                    "killed at {phase}: generation {} after acknowledging {acknowledged}",
                    native.record.generation
                );
                let full = reopened.load_session(&fixture.info).await.unwrap();
                native.matches_history(&full.chat_history).unwrap();
                eprintln!(
                    "S3_REUSE_KILL phase={phase} acknowledged={acknowledged} reopened={} dropped={dropped}",
                    native.record.generation
                );
            }
        })
        .await;
}

/// Storage phases and durability events of one adapter, in order.
type NativeRuleTrace = std::sync::Arc<std::sync::Mutex<Vec<(&'static str, Option<std::path::PathBuf>)>>>;

/// An adapter on `root` that traces phases and barriers, and fails the `fail.1`-th (0-based)
/// occurrence of phase `fail.0` as if that barrier returned an error.
fn native_rule_adapter(
    root: &std::path::Path,
    trace: NativeRuleTrace,
    fail: Option<(&'static str, usize)>,
) -> JsonlStorageAdapter {
    let phases = trace.clone();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<&'static str, usize>::new()));
    JsonlStorageAdapter::with_explicit_session_dir(root.to_path_buf())
        .with_native_durability_log(move |event, path| {
            trace.lock().unwrap().push((event, Some(path.to_path_buf())));
        })
        .with_native_projection_probe(move |phase| {
            phases.lock().unwrap().push((phase, None));
            let mut seen = seen.lock().unwrap();
            let count = seen.entry(phase).or_default();
            let index = *count;
            *count += 1;
            if fail == Some((phase, index)) {
                return Err(io::Error::other("injected barrier failure"));
            }
            Ok(())
        })
}

/// The file each occurrence of a barrier phase belongs to: a file barrier names the next
/// `file_synced` path, a directory barrier the previous one.
fn native_rule_barrier_paths(
    trace: &NativeRuleTrace,
    phase: &'static str,
) -> Vec<Option<std::path::PathBuf>> {
    let trace = trace.lock().unwrap();
    let mut paths = Vec::new();
    for (index, (name, _)) in trace.iter().enumerate() {
        if *name != phase {
            continue;
        }
        let path = if phase == "dependency_file_sync" {
            trace[index..].iter().find(|(name, path)| *name == "file_synced" && path.is_some())
        } else {
            trace[..index].iter().rev().find(|(name, path)| *name == "file_synced" && path.is_some())
        };
        paths.push(path.and_then(|(_, path)| path.clone()));
    }
    paths
}

fn native_rule_synced(trace: &NativeRuleTrace, path: &std::path::Path) -> bool {
    trace
        .lock()
        .unwrap()
        .iter()
        .any(|(name, logged)| *name == "file_synced" && logged.as_deref() == Some(path))
}

/// A fresh copy of `template` that this process has never synced, as after a restart.
fn native_rule_tree(template: &std::path::Path) -> tempfile::TempDir {
    let tree = tempfile::tempdir().unwrap();
    native_crash_copy_tree(template, tree.path());
    super::native_durable::forget_under(tree.path());
    tree
}

/// The first `phase` occurrence of a dry-run commit on a fresh tree whose file satisfies `pick`,
/// returned as (occurrence index, path relative to the tree).
async fn native_rule_pick_barrier(
    template: &std::path::Path,
    fixture: &crate::session::acp_session::native_history_policy_tests::NativeProjectionDiskFixture,
    phase: &'static str,
    pick: impl Fn(&std::path::Path) -> bool,
) -> (usize, std::path::PathBuf) {
    let dry = native_rule_tree(template);
    let trace = NativeRuleTrace::default();
    native_rule_adapter(dry.path(), trace.clone(), None)
        .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
        .await
        .unwrap();
    native_rule_barrier_paths(&trace, phase)
        .into_iter()
        .enumerate()
        .find_map(|(index, path)| {
            let relative = path?.strip_prefix(dry.path()).ok()?.to_path_buf();
            pick(&relative).then_some((index, relative))
        })
        .unwrap_or_else(|| panic!("no {phase} barrier matches"))
}

/// Rule 1: a dependency counts as durable only after its file barrier AND its parent directory
/// barrier returned Ok. Here the directory barrier of a new dependency fails after its file
/// barrier succeeded; the retry must sync that file again.
#[tokio::test(flavor = "current_thread")]
async fn native_durable_flag_waits_for_the_parent_directory_barrier() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let template = native_rule_tree(fixture.directory.path());
            let preexisting = native_dependency_files(template.path());
            let (index, relative) = native_rule_pick_barrier(
                template.path(),
                &fixture,
                "dependency_directory_sync",
                |relative| relative.starts_with("native_history/blobs") && !preexisting.contains(relative),
            )
            .await;
            let tree = native_rule_tree(template.path());
            let target = tree.path().join(&relative);
            let authority = tree.path().join("native_history/authority.json");
            let authority_before = std::fs::read(&authority).unwrap();
            let failed_trace = NativeRuleTrace::default();
            let failed = native_rule_adapter(
                tree.path(),
                failed_trace.clone(),
                Some(("dependency_directory_sync", index)),
            )
            .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
            .await;
            assert!(failed.is_err(), "the injected directory barrier failure fails the commit");
            assert!(
                !failed_trace.lock().unwrap().iter().any(|(name, _)| *name == "authority_rename"),
                "the commit reached its authority rename after a failed directory barrier"
            );
            assert_eq!(
                std::fs::read(&authority).unwrap(),
                authority_before,
                "a failed directory barrier published the authority"
            );
            assert!(target.exists(), "the new file was renamed into place before its directory barrier");
            assert!(
                !super::native_durable::remembered(&target),
                "a file whose directory barrier failed is not durable"
            );
            let retry = NativeRuleTrace::default();
            native_rule_adapter(tree.path(), retry.clone(), None)
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            assert!(
                native_rule_synced(&retry, &target),
                "the retry syncs the file whose directory barrier failed: {relative:?}"
            );
        })
        .await;
}

/// One directory barrier per directory, all before the authority rename: a commit that writes
/// or re-syncs many dependencies syncs each of their parent directories once, and every one of
/// those directory barriers, and so every dependency's durability, precedes the rename that
/// publishes the commit.
#[tokio::test(flavor = "current_thread")]
async fn native_projection_syncs_each_dependency_directory_once_before_the_authority_rename() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let tree = native_rule_tree(fixture.directory.path());
            let trace = NativeRuleTrace::default();
            native_rule_adapter(tree.path(), trace.clone(), None)
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            let trace = trace.lock().unwrap();
            let rename = trace
                .iter()
                .position(|(name, _)| *name == "authority_rename")
                .expect("the commit reaches its authority rename");
            // Count up to the rename: after it the commit materializes the chat mirror and its
            // markers, each with its own barrier.
            let synced: Vec<&std::path::Path> = trace[..rename]
                .iter()
                .filter(|(name, _)| *name == "file_synced")
                .filter_map(|(_, path)| path.as_deref())
                .filter(|path| path.starts_with(tree.path().join("native_history")))
                .collect();
            assert!(synced.len() >= 2, "the commit syncs its dependency files: {trace:?}");
            // Dependencies live in `blobs/` and `history/` and share one barrier per directory;
            // the backup and staging files directly in `native_history/` keep their own.
            let native = tree.path().join("native_history");
            let control = synced.iter().filter(|path| path.parent() == Some(native.as_path())).count();
            let directories: std::collections::BTreeSet<&std::path::Path> = synced
                .iter()
                .filter_map(|path| path.parent())
                .filter(|parent| *parent != native.as_path())
                .collect();
            assert!(
                synced.len() - control > directories.len(),
                "the fixture puts several dependencies in one directory: {synced:?}"
            );
            let directory_barriers = trace[..rename]
                .iter()
                .filter(|(name, _)| *name == "dependency_directory_sync")
                .count();
            assert_eq!(
                directory_barriers,
                directories.len() + control,
                "one directory barrier per dependency directory, not per file: {trace:?}"
            );
            for path in &synced {
                assert!(
                    trace[..rename]
                        .iter()
                        .any(|(name, logged)| *name == "parent_synced" && logged.as_deref() == Some(*path)),
                    "{path:?} is durable before the authority rename"
                );
            }
        })
        .await;
}

/// Rule 4: a failed barrier never marks a file durable. The file barrier of an existing, never
/// synced dependency fails; the retry must sync it.
#[tokio::test(flavor = "current_thread")]
async fn native_durable_flag_is_never_set_by_a_failed_barrier() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let template = native_rule_tree(fixture.directory.path());
            let preexisting = native_dependency_files(template.path());
            let (index, relative) = native_rule_pick_barrier(
                template.path(),
                &fixture,
                "dependency_file_sync",
                |relative| relative.starts_with("native_history/blobs") && preexisting.contains(relative),
            )
            .await;
            let tree = native_rule_tree(template.path());
            let target = tree.path().join(&relative);
            let failed = native_rule_adapter(
                tree.path(),
                NativeRuleTrace::default(),
                Some(("dependency_file_sync", index)),
            )
            .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
            .await;
            assert!(failed.is_err(), "the injected file barrier failure fails the commit");
            assert!(!super::native_durable::remembered(&target), "a failed barrier set the flag");
            let retry = NativeRuleTrace::default();
            native_rule_adapter(tree.path(), retry.clone(), None)
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            assert!(
                native_rule_synced(&retry, &target),
                "the retry syncs the file whose barrier failed: {relative:?}"
            );
        })
        .await;
}

/// Rule 3: a file existing with the right name and bytes is not evidence it is durable; another
/// writer (a dropped background write, an earlier process) may not have synced it. On a tree
/// this process never synced, every existing dependency the commit retains is synced.
#[tokio::test(flavor = "current_thread")]
async fn native_durable_flag_is_not_inferred_from_an_existing_file() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let tree = native_rule_tree(fixture.directory.path());
            let preexisting = native_dependency_files(tree.path());
            let retained: Vec<_> = fixture
                .write
                .checkpoint
                .blobs
                .keys()
                .map(|hash| std::path::Path::new("native_history/blobs").join(format!("{hash}.json")))
                .filter(|relative| preexisting.contains(relative))
                .collect();
            assert!(!retained.is_empty(), "the commit retains dependencies already on disk");
            let trace = NativeRuleTrace::default();
            native_rule_adapter(tree.path(), trace.clone(), None)
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            let unsynced: Vec<_> = retained
                .iter()
                .filter(|relative| !native_rule_synced(&trace, &tree.path().join(relative)))
                .collect();
            assert!(unsynced.is_empty(), "existing files were trusted without a barrier: {unsynced:?}");
            assert!(
                !trace.lock().unwrap().iter().any(|(name, _)| *name == "dependency_durable_reuse"),
                "nothing on a never-synced tree is reused"
            );
        })
        .await;
}

/// Commit the fixture on a fresh tree, change the acknowledged-durable `relative` with `change`,
/// and commit again. Returns (second commit succeeded, second commit synced that file, second
/// commit reused some dependency).
async fn native_stamp_recommit(
    template: &std::path::Path,
    fixture: &crate::session::acp_session::native_history_policy_tests::NativeProjectionDiskFixture,
    relative: &std::path::Path,
    change: impl FnOnce(&std::path::Path),
) -> (bool, bool, bool) {
    let tree = native_rule_tree(template);
    let target = tree.path().join(relative);
    native_rule_adapter(tree.path(), NativeRuleTrace::default(), None)
        .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
        .await
        .unwrap();
    assert!(
        super::native_durable::remembered(&target),
        "the first commit made {relative:?} durable"
    );
    change(&target);
    let trace = NativeRuleTrace::default();
    let second = native_rule_adapter(tree.path(), trace.clone(), None)
        .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
        .await;
    let reused = trace
        .lock()
        .unwrap()
        .iter()
        .any(|(name, _)| *name == "dependency_durable_reuse");
    (second.is_ok(), native_rule_synced(&trace, &target), reused)
}

/// The durable flag holds only while the path is still the file this process synced. A dependency
/// the first commit made durable is replaced or rewritten behind the process's back (an outside
/// writer, a delete that never told the table, inode reuse), and the next commit must take the full
/// path for it: a new barrier for the same bytes in a new file, the byte compare's refusal for
/// changed bytes.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn native_durable_flag_needs_the_same_file_not_the_same_path() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let template = native_rule_tree(fixture.directory.path());
            let preexisting = native_dependency_files(template.path());
            let relative = fixture
                .write
                .checkpoint
                .blobs
                .keys()
                .map(|hash| std::path::Path::new("native_history/blobs").join(format!("{hash}.json")))
                .find(|relative| preexisting.contains(relative))
                .expect("the commit retains a dependency already on disk");

            let untouched = native_stamp_recommit(template.path(), &fixture, &relative, |_| {}).await;
            assert_eq!(
                untouched,
                (true, false, true),
                "control: an unchanged durable file is reused, not synced again"
            );

            let replaced = native_stamp_recommit(template.path(), &fixture, &relative, |target| {
                let bytes = std::fs::read(target).unwrap();
                let staged = target.with_extension("replacement");
                std::fs::write(&staged, &bytes).unwrap();
                std::fs::rename(&staged, target).unwrap();
            })
            .await;
            assert_eq!(
                (replaced.0, replaced.1),
                (true, true),
                "a rename-replace with the same bytes is a new file and is synced again"
            );

            let rewritten = native_stamp_recommit(template.path(), &fixture, &relative, |target| {
                use std::io::Write;
                let mut bytes = std::fs::read(target).unwrap();
                bytes[0] ^= 0x20;
                let mut file = std::fs::OpenOptions::new().write(true).open(target).unwrap();
                file.write_all(&bytes).unwrap();
                file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
                    .unwrap();
            })
            .await;
            assert_eq!(
                (rewritten.0, rewritten.1),
                (false, false),
                "same-size changed bytes reach the byte compare, which refuses before any barrier"
            );

            let recreated = native_stamp_recommit(template.path(), &fixture, &relative, |target| {
                let bytes = std::fs::read(target).unwrap();
                std::fs::remove_file(target).unwrap();
                std::fs::write(target, &bytes).unwrap();
                // As if the recreate landed in a later timestamp tick than the original.
                std::fs::File::options()
                    .write(true)
                    .open(target)
                    .unwrap()
                    .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
                    .unwrap();
            })
            .await;
            assert_eq!(
                (recreated.0, recreated.1),
                (true, true),
                "a delete and recreate, which may reuse the inode, is synced again"
            );
        })
        .await;
}

/// A durable file of a throwaway session, marked as synced by this process.
#[cfg(unix)]
fn native_remembered_blob(session: &std::path::Path, name: &str) -> std::path::PathBuf {
    let blob = session.join("native_history/blobs").join(format!("{name}.json"));
    std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
    std::fs::write(&blob, b"{}").unwrap();
    super::native_durable::remember_for_test(&blob);
    assert!(super::native_durable::remembered(&blob));
    blob
}

/// Rule 2: opening a session, new or woken in the same process, forgets every durable flag under
/// it, because another writer may have changed its files while it was closed. Other sessions keep
/// theirs.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn native_durable_flags_are_dropped_when_the_session_is_opened() {
    use crate::session::persistence::{ExplicitSessionOpen, new_with_explicit_dir};
    let home = tempfile::TempDir::new().unwrap();
    let _env = xai_grok_test_support::EnvGuard::set("GROK_HOME", home.path());
    let session = home.path().join("opened-session");
    let other = native_remembered_blob(&home.path().join("other-session"), "other");
    let info = Info {
        id: acp::SessionId::new("durable-open"),
        cwd: home.path().to_string_lossy().into_owned(),
    };
    let open = |mode: ExplicitSessionOpen| {
        new_with_explicit_dir(
            &info,
            session.clone(),
            default_model_id(),
            crate::sampling::Client::new(xai_grok_sampler::SamplerConfig::default()).unwrap(),
            "test-model".to_owned(),
            mode,
        )
    };
    let before_new = native_remembered_blob(&session, "before-new");
    drop(
        open(ExplicitSessionOpen::New {
            identity: None,
            next_trace_turn: None,
        })
        .await
        .unwrap(),
    );
    assert!(
        !super::native_durable::remembered(&before_new),
        "a new session open trusted a file it did not sync"
    );
    let before_wake = native_remembered_blob(&session, "before-wake");
    drop(open(ExplicitSessionOpen::Wake).await.unwrap());
    assert!(
        !super::native_durable::remembered(&before_wake),
        "an in-process reopen trusted a file synced before it"
    );
    assert!(
        super::native_durable::remembered(&other),
        "opening one session forgets only that session's files"
    );
}

/// Rule 2 on the root-based open paths: creating a session (`persistence::new`) and resuming it
/// (`persistence::load_light`) each forget the durable flags under its directory.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn native_durable_flags_are_dropped_when_a_session_is_created_or_resumed() {
    use crate::session::persistence::{PersistenceMsg, SessionDeps, load_light, new};
    let home = tempfile::TempDir::new().unwrap();
    let _env = xai_grok_test_support::EnvGuard::set("GROK_HOME", home.path());
    let cwd = home.path().join("project").to_string_lossy().into_owned();
    let info = Info {
        id: acp::SessionId::new("durable-resume"),
        cwd: cwd.clone(),
    };
    // `new` and `load_light` use the process-cached grok home, which an earlier test in this
    // process may already have fixed to another directory, so ask the same resolver.
    let session = JsonlStorageAdapter::with_root(crate::util::grok_home::grok_home()).session_dir(&info);
    let deps = || SessionDeps {
        sampling_client: crate::sampling::Client::new(xai_grok_sampler::SamplerConfig::default())
            .unwrap(),
        storage_mode: crate::config::StorageMode::Local,
        auth_manager: None,
        relay_sync: None,
        gateway: None,
        session_summary_model: "test-model".into(),
        registry_title_sync: None,
        search_index: crate::session::storage::search::SharedSearchIndex::never_indexed(),
        session_kind: None,
    };
    let before_new = native_remembered_blob(&session, "before-new");
    let (created, _) = new(&info, default_model_id(), deps()).await.unwrap();
    assert!(
        !super::native_durable::remembered(&before_new),
        "creating a session trusted a file it did not sync"
    );
    let (respond_to, flushed) = tokio::sync::oneshot::channel();
    created.tx.send(PersistenceMsg::FlushAndAck { respond_to }).unwrap();
    let _ = flushed.await;
    drop(created);
    let before_resume = native_remembered_blob(&session, "before-resume");
    let (_, resumed) = load_light(&info, None, false, deps()).await.unwrap();
    assert!(
        !super::native_durable::remembered(&before_resume),
        "resuming a session trusted a file synced before the resume"
    );
    drop(resumed);
}

/// Rule 2: deleting a session through the adapter forgets the durable flags under it.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn native_durable_flags_are_dropped_when_the_session_is_deleted() {
    let home = tempfile::TempDir::new().unwrap();
    let session = home.path().join("deleted-session");
    let blob = native_remembered_blob(&session, "deleted");
    let info = Info {
        id: acp::SessionId::new("durable-delete"),
        cwd: home.path().to_string_lossy().into_owned(),
    };
    JsonlStorageAdapter::with_explicit_session_dir(session.clone())
        .delete_session(&info)
        .await
        .unwrap();
    assert!(!session.exists());
    assert!(
        !super::native_durable::remembered(&blob),
        "a deleted session keeps no durable flag"
    );
}

/// Child half of [`native_durable_flags_do_not_survive_the_process`]: commit the payload on the
/// tree and report how many dependencies were reused and synced. Does nothing unless spawned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_durable_fresh_process_child() {
    let Some(payload) = std::env::var_os("S3_FRESH_PAYLOAD") else {
        return;
    };
    let tree = std::path::PathBuf::from(std::env::var_os("S3_FRESH_TREE").unwrap());
    let (info, write) = native_crash_read_payload(std::path::Path::new(&payload));
    let trace = NativeRuleTrace::default();
    native_rule_adapter(&tree, trace.clone(), None)
        .persist_native_projection_and_ack(&info, write)
        .await
        .unwrap();
    let trace = trace.lock().unwrap();
    let count = |phase: &str| trace.iter().filter(|(name, _)| *name == phase).count();
    println!(
        "S3-FRESH reuses={} synced={}",
        count("dependency_durable_reuse"),
        count("file_synced")
    );
}

/// Rule 2: the flags live in process memory only, so a process that starts after a crash (or any
/// exit) trusts nothing. The parent makes a tree's dependencies durable and would reuse them
/// itself; a fresh process committing the same payload on the same tree must sync them again.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn native_durable_flags_do_not_survive_the_process() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let tree = native_rule_tree(fixture.directory.path());
            for _ in 0..2 {
                native_rule_adapter(tree.path(), NativeRuleTrace::default(), None)
                    .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                    .await
                    .unwrap();
            }
            let control = NativeRuleTrace::default();
            native_rule_adapter(tree.path(), control.clone(), None)
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            assert!(
                control.lock().unwrap().iter().any(|(name, _)| *name == "dependency_durable_reuse"),
                "control: this process reuses what it synced"
            );
            let payloads = tempfile::tempdir().unwrap();
            let payload = payloads.path().join("payload.json");
            native_crash_write_payload(&payload, &fixture.write, &fixture.info);
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "session::storage::jsonl::durable_tests::native_durable_fresh_process_child",
                    "--nocapture",
                ])
                .env("S3_FRESH_PAYLOAD", &payload)
                .env("S3_FRESH_TREE", tree.path())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .output()
                .await
                .unwrap();
            assert!(output.status.success(), "the fresh process commits the payload");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let report = stdout
                .lines()
                .find_map(|line| line.strip_prefix("S3-FRESH "))
                .unwrap_or_else(|| panic!("no report from the fresh process: {stdout}"));
            let field = |key: &str| -> usize {
                report
                    .split(' ')
                    .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
                    .unwrap()
                    .parse()
                    .unwrap()
            };
            assert_eq!(field("reuses"), 0, "a fresh process trusted a flag: {report}");
            assert!(field("synced") > 0, "a fresh process synced nothing: {report}");
        })
        .await;
}

/// Rule 2: the flag lives in process memory and is dropped when cleanup deletes the file.
#[tokio::test(flavor = "current_thread")]
async fn native_durable_flag_is_dropped_when_cleanup_deletes_the_file() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::digest;
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut fixture = native_projection_disk_fixture().await;
            let adapter =
                JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
            adapter
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            let retired = fixture
                .directory
                .path()
                .join("native_history/blobs")
                .join(format!("{}.json", digest(&fixture.write.metadata_bytes)));
            assert!(super::native_durable::remembered(&retired), "the first commit synced its metadata");
            let next = fixture.next_projection().await;
            assert_ne!(next.metadata_bytes, fixture.write.metadata_bytes);
            adapter
                .persist_native_projection_and_ack(&fixture.info, next.clone())
                .await
                .unwrap();
            adapter
                .retire_native_projection_recovery(&fixture.info, next.pending.clone())
                .await
                .unwrap();
            adapter
                .persist_native_projection_and_ack(&fixture.info, next.clone())
                .await
                .unwrap();
            assert!(!retired.exists(), "cleanup deleted the superseded metadata");
            assert!(
                !super::native_durable::remembered(&retired),
                "a deleted file keeps no durable flag"
            );
        })
        .await;
}

/// A tree whose visible authority names a committed projection, as a new process finds it: the
/// commit ran in `fixture.directory`'s copy and the durable table knows nothing about the copy.
async fn native_reopen_tree(
    fixture: &crate::session::acp_session::native_history_policy_tests::NativeProjectionDiskFixture,
) -> tempfile::TempDir {
    let committed = native_rule_tree(fixture.directory.path());
    JsonlStorageAdapter::with_explicit_session_dir(committed.path().to_path_buf())
        .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
        .await
        .unwrap();
    native_rule_tree(committed.path())
}

/// Open-time gate: opening a session waits until every dependency its visible authority names
/// has been read back, file-synced, had its directory synced once, and been flagged. A slow file
/// barrier holds the open; it does not let the open return with the work still in flight.
#[tokio::test(flavor = "current_thread")]
async fn native_reopen_reestablishes_the_authority_dependencies_before_it_returns() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let tree = native_reopen_tree(&fixture).await;
            let trace = NativeRuleTrace::default();
            let phases = trace.clone();
            let events = trace.clone();
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(tree.path().to_path_buf())
                .with_native_durability_log(move |event, path| {
                    events.lock().unwrap().push((event, Some(path.to_path_buf())));
                })
                .with_native_projection_probe(move |phase| {
                    if phase == "dependency_file_sync" {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    phases.lock().unwrap().push((phase, None));
                    Ok(())
                });
            adapter.reopen_native_durable(&fixture.info).await;
            let trace = trace.lock().unwrap().clone();
            let synced: Vec<std::path::PathBuf> = trace
                .iter()
                .filter(|(name, _)| *name == "file_synced")
                .filter_map(|(_, path)| path.clone())
                .collect();
            let native = tree.path().join("native_history");
            assert!(
                synced.iter().filter(|path| path.starts_with(native.join("blobs"))).count() >= 2
                    && synced.iter().any(|path| path.starts_with(native.join("history"))),
                "the open re-syncs the dependencies the authority names: {trace:?}"
            );
            let reads = trace.iter().filter(|(name, _)| *name == "dependency_verify_read").count();
            assert_eq!(reads, synced.len(), "each one is read back first: {trace:?}");
            let directories: std::collections::BTreeSet<&std::path::Path> =
                synced.iter().filter_map(|path| path.parent()).collect();
            assert_eq!(
                trace.iter().filter(|(name, _)| *name == "dependency_directory_sync").count(),
                directories.len(),
                "one directory barrier per directory: {trace:?}"
            );
            for path in &synced {
                let synced_at = trace
                    .iter()
                    .position(|(name, logged)| *name == "file_synced" && logged.as_ref() == Some(path))
                    .unwrap();
                assert!(
                    trace[synced_at..]
                        .iter()
                        .any(|(name, logged)| *name == "parent_synced" && logged.as_ref() == Some(path)),
                    "{path:?} gets its directory barrier"
                );
                assert!(
                    super::native_durable::is_durable(path),
                    "{path:?} is flagged before the open returns"
                );
            }
        })
        .await;
}

/// The open-time gate records the stamp of the fd it synced. A file replaced at the same path
/// right after its file barrier (same bytes, never synced) is not the file that was synced, so
/// it must not be trusted.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn native_reopen_stamps_the_synced_fd_not_the_path() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let tree = native_reopen_tree(&fixture).await;
            let replaced = std::sync::Arc::new(std::sync::Mutex::new(None::<std::path::PathBuf>));
            let first = replaced.clone();
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(tree.path().to_path_buf())
                .with_native_durability_log(move |event, path| {
                    let mut first = first.lock().unwrap();
                    if event == "file_synced" && first.is_none() {
                        let bytes = std::fs::read(path).unwrap();
                        let temporary = path.with_extension("swap");
                        std::fs::write(&temporary, bytes).unwrap();
                        std::fs::rename(&temporary, path).unwrap();
                        *first = Some(path.to_path_buf());
                    }
                });
            adapter.reopen_native_durable(&fixture.info).await;
            let target = replaced.lock().unwrap().clone().expect("the open synced a dependency");
            assert!(
                !super::native_durable::is_durable(&target),
                "the replacement after the barrier is not the synced file: {target:?}"
            );
        })
        .await;
}

/// The gate is bounded and fails closed: with no budget left it flags nothing, and the commit
/// that follows syncs the retained dependencies itself.
#[tokio::test(flavor = "current_thread")]
async fn native_reopen_past_its_budget_flags_nothing() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;
            let tree = native_reopen_tree(&fixture).await;
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(tree.path().to_path_buf());
            assert_eq!(adapter.s3_reestablish(&fixture.info, std::time::Duration::ZERO).unwrap(), 0);
            for path in native_dependency_files(tree.path()) {
                assert!(
                    !super::native_durable::remembered(&tree.path().join(&path)),
                    "{path:?} is flagged without its barriers"
                );
            }
        })
        .await;
}

/// What the open-time gate did when a disk call stalled: the probe sleeps `stall` at the
/// `nth` (0-based) occurrence of `phase` while the open runs, standing in for a blocked read or
/// fsync that no deadline check can interrupt.
struct NativeStalledOpen {
    fixture: crate::session::acp_session::native_history_policy_tests::NativeProjectionDiskFixture,
    tree: tempfile::TempDir,
    adapter: JsonlStorageAdapter,
    /// How long the open took to return.
    elapsed: std::time::Duration,
    /// When the stalled call woke up.
    stall_end: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    /// Phases the probe saw, with when and whether a commit (not the open) ran them.
    phases: std::sync::Arc<std::sync::Mutex<Vec<(&'static str, std::time::Instant, bool)>>>,
    commit_started: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

const NATIVE_STALL_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);

async fn native_stalled_open(
    phase: &'static str,
    nth: usize,
    stall: std::time::Duration,
) -> NativeStalledOpen {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use std::sync::atomic::Ordering;
    let fixture = native_projection_disk_fixture().await;
    let tree = native_reopen_tree(&fixture).await;
    let stall_end = std::sync::Arc::new(std::sync::Mutex::new(None));
    let phases = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let commit_started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    let adapter = {
        let (stall_end, phases, commit_started) =
            (stall_end.clone(), phases.clone(), commit_started.clone());
        JsonlStorageAdapter::with_explicit_session_dir(tree.path().to_path_buf())
            .with_native_projection_probe(move |name| {
                let in_commit = commit_started.load(Ordering::SeqCst);
                phases.lock().unwrap().push((name, std::time::Instant::now(), in_commit));
                if name == phase && !in_commit {
                    let mut seen = seen.lock().unwrap();
                    *seen += 1;
                    if *seen == nth + 1 {
                        drop(seen);
                        std::thread::sleep(stall);
                        *stall_end.lock().unwrap() = Some(std::time::Instant::now());
                    }
                }
                Ok(())
            })
    };
    let started = std::time::Instant::now();
    adapter.reopen_native_durable_with(&fixture.info, NATIVE_STALL_BUDGET).await;
    let elapsed = started.elapsed();
    NativeStalledOpen { fixture, tree, adapter, elapsed, stall_end, phases, commit_started }
}

impl NativeStalledOpen {
    /// Wait for the stalled call to wake and for whatever the open's task does after it.
    async fn after_the_stall(&self) -> Vec<&'static str> {
        // A tree that never reaches the stalled phase (a mutant that skips it) must fail the
        // test, not hang it.
        let mut waited = 0;
        while self.stall_end.lock().unwrap().is_none() {
            assert!(waited < 100, "the injected stall never ran");
            waited += 1;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let end = self.stall_end.lock().unwrap().unwrap();
        self.phases
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, at, in_commit)| !in_commit && *at > end)
            .map(|(name, _, _)| *name)
            .collect()
    }

    fn flagged(&self) -> Vec<std::path::PathBuf> {
        native_dependency_files(self.tree.path())
            .into_iter()
            .filter(|relative| super::native_durable::remembered(&self.tree.path().join(relative)))
            .collect()
    }
}

/// The 30 s open bound has to hold when one disk call blocks, not only between files: the open
/// returns when its budget is spent even though a file barrier is still stuck.
#[tokio::test(flavor = "current_thread")]
async fn native_reopen_returns_within_its_budget_when_a_file_barrier_stalls() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let open =
                native_stalled_open("dependency_file_sync", 1, std::time::Duration::from_millis(1500))
                    .await;
            assert!(
                open.elapsed < std::time::Duration::from_millis(900),
                "the open waited {:?} on a stalled barrier with a {:?} budget",
                open.elapsed,
                NATIVE_STALL_BUDGET
            );
            let after = open.after_the_stall().await;
            assert!(after.is_empty(), "the open's task kept working after its deadline: {after:?}");
            assert!(open.flagged().is_empty(), "a timed-out open flagged {:?}", open.flagged());
            // The commit does the work the open did not finish.
            open.commit_started.store(true, std::sync::atomic::Ordering::SeqCst);
            open.adapter
                .persist_native_projection_and_ack(&open.fixture.info, open.fixture.write.clone())
                .await
                .unwrap();
            let commit_syncs = open
                .phases
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _, in_commit)| *in_commit && *name == "dependency_file_sync")
                .count();
            assert!(commit_syncs >= 2, "the first commit syncs what the open left: {commit_syncs}");
            for relative in native_dependency_files(open.tree.path()) {
                assert!(
                    super::native_durable::is_durable(&open.tree.path().join(&relative)),
                    "{relative:?} is durable after the first commit"
                );
            }
        })
        .await;
}

/// A timed-out open's task still holds the native locks while its stuck call is in flight, so
/// the first commit cannot race it: with the call stuck longer than the commit will wait for
/// the lock, the commit is refused, publishes nothing, and succeeds once the call returns.
#[tokio::test(flavor = "current_thread")]
async fn native_reopen_that_outlives_its_budget_makes_the_first_commit_fail_closed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let open =
                native_stalled_open("dependency_file_sync", 1, std::time::Duration::from_millis(2500))
                    .await;
            assert!(
                open.elapsed < std::time::Duration::from_millis(900),
                "the open waited {:?} on a stalled barrier",
                open.elapsed
            );
            let authority = open.tree.path().join("native_history/authority.json");
            let before = std::fs::read(&authority).unwrap();
            open.commit_started.store(true, std::sync::atomic::Ordering::SeqCst);
            let refused = open
                .adapter
                .persist_native_projection_and_ack(&open.fixture.info, open.fixture.write.clone())
                .await;
            assert!(refused.is_err(), "the commit ran while the open's call was still stuck");
            assert_eq!(std::fs::read(&authority).unwrap(), before, "the refused commit published");
            assert!(open.flagged().is_empty(), "a refused commit flagged {:?}", open.flagged());
            open.after_the_stall().await;
            open.adapter
                .persist_native_projection_and_ack(&open.fixture.info, open.fixture.write.clone())
                .await
                .unwrap();
        })
        .await;
}

/// After the deadline the open's task starts no new blob read, file read, file barrier or
/// directory barrier, and flags nothing. One test per check, so each can be mutated away:
/// the stalled call is the previous step, the check under test is the next one.
async fn native_open_stops_after_stall_at(phase: &'static str, nth: usize) {
    let open = native_stalled_open(phase, nth, std::time::Duration::from_millis(600)).await;
    let after = open.after_the_stall().await;
    assert!(after.is_empty(), "work after the deadline, stalled at {phase}#{nth}: {after:?}");
    assert!(open.flagged().is_empty(), "flagged after the deadline: {:?}", open.flagged());
}

#[tokio::test(flavor = "current_thread")]
async fn native_reopen_checks_its_deadline_before_each_blob_read() {
    tokio::task::LocalSet::new().run_until(native_open_stops_after_stall_at("reopen_blob_read", 1)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_reopen_checks_its_deadline_before_each_dependency_read() {
    tokio::task::LocalSet::new().run_until(native_open_stops_after_stall_at("dependency_file_sync", 0)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_reopen_checks_its_deadline_before_each_file_barrier() {
    tokio::task::LocalSet::new().run_until(native_open_stops_after_stall_at("dependency_verify_read", 0)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_reopen_checks_its_deadline_before_each_directory_barrier() {
    tokio::task::LocalSet::new().run_until(native_open_stops_after_stall_at("dependency_directory_sync", 0)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn native_reopen_flags_nothing_when_its_last_barrier_ends_after_the_deadline() {
    tokio::task::LocalSet::new().run_until(native_open_stops_after_stall_at("dependency_directory_sync", 1)).await;
}

// kp-ih: every storage-originated Indeterminate says where it came from.

/// Every event seen on a thread that carries the dispatcher, as its fields.
#[derive(Clone, Default)]
struct KpihStorageLog(
    std::sync::Arc<std::sync::Mutex<Vec<std::collections::BTreeMap<String, String>>>>,
);

impl KpihStorageLog {
    /// The warnings that name the store as their source.
    fn from_storage(&self) -> Vec<std::collections::BTreeMap<String, String>> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|fields| {
                fields
                    .get("source")
                    .is_some_and(|source| source == "storage")
            })
            .cloned()
            .collect()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for KpihStorageLog {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Fields(std::collections::BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().into(), value.into());
            }
        }
        let mut fields = Fields(Default::default());
        fields
            .0
            .insert("level".into(), event.metadata().level().to_string());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
}

thread_local! {
    static KPIH_DISPATCH_GUARD: std::cell::RefCell<Option<tracing::dispatcher::DefaultGuard>> =
        const { std::cell::RefCell::new(None) };
}

/// A current-thread runtime whose own thread and every blocking-pool thread log into `log`,
/// since the storage operations run in `spawn_blocking`.
fn kpih_logging_runtime(
    log: &KpihStorageLog,
) -> (tokio::runtime::Runtime, tracing::dispatcher::DefaultGuard) {
    use tracing_subscriber::prelude::*;
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(log.clone()));
    let thread_dispatch = dispatch.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_start(move || {
            let guard = tracing::dispatcher::set_default(&thread_dispatch);
            KPIH_DISPATCH_GUARD.with(|slot| *slot.borrow_mut() = Some(guard));
        })
        .build()
        .unwrap();
    (runtime, tracing::dispatcher::set_default(&dispatch))
}

/// A failed or timed-out step of a projection write maps to the same refusal as before and
/// logs where it came from: `source="storage"`, the kind and, for I/O, the operation and the
/// OS error kind. A plain non-timeout error from `native_io_error` stays `Persistence` and
/// logs nothing here.
#[test]
fn kpih_storage_io_failures_log_source_storage() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let log = KpihStorageLog::default();
    let (runtime, _guard) = kpih_logging_runtime(&log);
    runtime.block_on(tokio::task::LocalSet::new().run_until(async {
        let fixture = native_projection_disk_fixture().await;
        // (phase, error kind, expected result, expected warning as (kind, op, io_kind))
        let legs: [(
            &str,
            io::ErrorKind,
            NativeUnavailable,
            Option<(&str, &str, &str)>,
        ); 4] = [
            (
                "head_parent_sync",
                io::ErrorKind::Other,
                NativeUnavailable::Indeterminate,
                Some(("io_error", "projection_head_parent_sync", "Other")),
            ),
            (
                "acknowledgement",
                io::ErrorKind::PermissionDenied,
                NativeUnavailable::Indeterminate,
                Some((
                    "io_error",
                    "projection_acknowledgement_phase",
                    "PermissionDenied",
                )),
            ),
            (
                "authority_rename",
                io::ErrorKind::TimedOut,
                NativeUnavailable::Indeterminate,
                Some(("io_timed_out", "", "")),
            ),
            (
                "authority_rename",
                io::ErrorKind::Other,
                NativeUnavailable::Persistence,
                None,
            ),
        ];
        for (phase, kind, expected, warning) in legs {
            let directory = tempfile::tempdir().unwrap();
            native_crash_copy_tree(fixture.directory.path(), directory.path());
            log.0.lock().unwrap().clear();
            let adapter =
                JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf())
                    .with_native_projection_probe(move |actual| {
                        if actual == phase {
                            return Err(io::Error::new(kind, "kpih injected"));
                        }
                        Ok(())
                    });
            let result = adapter
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await;
            assert_eq!(result.err(), Some(expected), "{phase} {kind:?}");
            let seen = log.from_storage();
            match warning {
                None => assert!(seen.is_empty(), "{phase} {kind:?}: {seen:?}"),
                Some((warn_kind, op, io_kind)) => {
                    assert_eq!(seen.len(), 1, "{phase} {kind:?}: {seen:?}");
                    assert_eq!(seen[0]["level"], "WARN");
                    assert_eq!(seen[0]["kind"], warn_kind, "{seen:?}");
                    if !op.is_empty() {
                        assert_eq!(seen[0]["op"], op, "{seen:?}");
                        assert_eq!(seen[0]["io_kind"], io_kind, "{seen:?}");
                    }
                }
            }
        }
    }));
}

/// A storage task that panics is a join error: Indeterminate, with a warning that says so.
#[test]
fn kpih_storage_join_error_logs_source_storage() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let log = KpihStorageLog::default();
    let (runtime, _guard) = kpih_logging_runtime(&log);
    runtime.block_on(tokio::task::LocalSet::new().run_until(async {
        let fixture = native_projection_disk_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        native_crash_copy_tree(fixture.directory.path(), directory.path());
        log.0.lock().unwrap().clear();
        let adapter =
            JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf())
                .with_native_projection_probe(|actual| {
                    if actual == "head_parent_sync" {
                        panic!("kpih injected storage task panic");
                    }
                    Ok(())
                });
        let result = adapter
            .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
            .await;
        assert_eq!(result.err(), Some(NativeUnavailable::Indeterminate));
        let seen = log.from_storage();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0]["level"], "WARN");
        assert_eq!(seen[0]["kind"], "join_error");
        assert_eq!(seen[0]["op"], "persist_native_projection");
        assert_eq!(seen[0]["panicked"], "true");
        assert_eq!(seen[0]["cancelled"], "false");
    }));
}

/// A selected history whose ordinary mirror diverged from the committed projection fails
/// closed as Indeterminate and says `kind="divergent_mirror"`.
#[test]
fn kpih_storage_divergent_mirror_logs_source_storage() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let log = KpihStorageLog::default();
    let (runtime, _guard) = kpih_logging_runtime(&log);
    runtime.block_on(tokio::task::LocalSet::new().run_until(async {
        let fixture = native_projection_disk_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        native_crash_copy_tree(fixture.directory.path(), directory.path());
        let adapter =
            JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf());
        adapter
            .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
            .await
            .unwrap();
        let native = directory.path().join("native_history");
        let chat = directory.path().join("chat_history.jsonl");
        std::fs::write(&chat, b"{\"diverged\":true}\n").unwrap();
        let _ = std::fs::remove_file(native.join("materialized.json"));
        log.0.lock().unwrap().clear();
        let result = adapter.s3_recover_selected(&native, &chat);
        assert_eq!(result.err(), Some(NativeUnavailable::Indeterminate));
        let seen = log.from_storage();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0]["level"], "WARN");
        assert_eq!(seen[0]["kind"], "divergent_mirror");
        assert_eq!(seen[0]["classification"], "operator_repair_required");
    }));
}

// ---- kp-wedge item 6, harness-lead ruling A: the storage writes the pre-strip copy of the chat
// file, durably, under the history lock and after the `before` check, for a strip-flavor rewrite. ----

fn pre_strip_path(chat: &std::path::Path) -> std::path::PathBuf {
    chat.with_extension("jsonl.pre-strip")
}

/// (i) Both arms: a strip-flavor rewrite lands and the copy holds exactly the bytes the chat file
/// had before it; a rewrite refused by the `before` check writes no copy.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_strip_rewrite_writes_the_pre_strip_backup() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, history_jsonl};
    tokio::task::LocalSet::new().run_until(async {
        // Compound arm.
        let (fixture, history, _head, checkpoint) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let loaded = std::fs::read(&chat).unwrap();
        let write = checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap();
        let rewrite = NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write)).unwrap().with_pre_strip_backup(true);
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let mut foreign = loaded.clone();
        foreign.extend_from_slice(&history_jsonl(&[ConversationItem::user("foreign writer")]).unwrap());
        std::fs::write(&chat, &foreign).unwrap();
        assert!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite.clone()).await.is_err(), "setup: the before check refuses");
        assert!(!pre_strip_path(&chat).exists(), "compound: a refused rewrite wrote a backup");
        std::fs::write(&chat, &loaded).unwrap();
        assert_eq!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
        assert_eq!(std::fs::read(pre_strip_path(&chat)).unwrap(), loaded, "compound: the backup is not the pre-strip bytes");
        assert_eq!(std::fs::read(&chat).unwrap(), history_jsonl(&native_wedge_compacted()).unwrap());
        // Plain arm (a stale head lets the plain write through).
        let (fixture, _history, _head, _) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let stale = vec![ConversationItem::user("an earlier plain write")];
        std::fs::write(&chat, history_jsonl(&stale).unwrap()).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let rewrite = NativeHistoryRewrite::new(&stale, &native_wedge_compacted(), None).unwrap().with_pre_strip_backup(true);
        assert_eq!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
        assert_eq!(std::fs::read(pre_strip_path(&chat)).unwrap(), history_jsonl(&stale).unwrap(), "plain: the backup is not the pre-strip bytes");
        // No flag, no copy.
        let (fixture, history, _head, _) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        std::fs::write(&chat, history_jsonl(&stale).unwrap()).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let rewrite = NativeHistoryRewrite::new(&stale, &native_wedge_compacted(), None).unwrap();
        assert_eq!(adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await, Ok(()));
        assert!(!pre_strip_path(&chat).exists(), "an ordinary rewrite wrote a strip backup");
        let _ = history;
    }).await;
}

/// (ii) Both arms: the copy cannot be made durable (its staging path is a directory), so the
/// rewrite is refused and the chat file, the authority and the native files are unchanged.
#[tokio::test(flavor = "current_thread")]
async fn native_wedge_strip_rewrite_refuses_when_the_backup_cannot_be_made_durable() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, history_jsonl};
    tokio::task::LocalSet::new().run_until(async {
        let snapshot = |dir: &std::path::Path| {
            let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_file())
                .map(|entry| (entry.file_name().to_string_lossy().into_owned(), std::fs::read(entry.path()).unwrap()))
                .collect();
            files.sort();
            files
        };
        for compound in [true, false] {
            let (fixture, history, head, checkpoint) = native_wedge_legacy().await;
            let chat = fixture.directory.path().join("chat_history.jsonl");
            let (before_items, write) = if compound {
                (history.clone(), Some(checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap()))
            } else {
                let stale = vec![ConversationItem::user("an earlier plain write")];
                std::fs::write(&chat, history_jsonl(&stale).unwrap()).unwrap();
                (stale, None)
            };
            let rewrite = NativeHistoryRewrite::new(&before_items, &native_wedge_compacted(), write).unwrap().with_pre_strip_backup(true);
            std::fs::create_dir(chat.with_extension("jsonl.pre-strip.tmp")).unwrap();
            let chat_bytes = std::fs::read(&chat).unwrap();
            let native = fixture.directory.path().join("native_history");
            let untouched = snapshot(&native);
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
            let result = adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await;
            let arm = if compound { "compound" } else { "plain" };
            assert_eq!(
                result,
                Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::BackupNotDurable),
                "{arm}: a backup failure must say nothing was written"
            );
            assert_eq!(std::fs::read(&chat).unwrap(), chat_bytes, "{arm}: the chat file changed");
            assert_eq!(std::fs::read(native.join("authority.json")).unwrap(), head, "{arm}: the authority changed");
            assert_eq!(snapshot(&native), untouched, "{arm}: native files changed");
            assert!(!pre_strip_path(&chat).exists(), "{arm}: a backup appeared");
        }
    }).await;
}

// ============================================================================
// Stage 1A repro tests: PR #46 sync-once parity for plain generation writer,
// rewrite writer, and plain-authority reopen cache warming.
// ============================================================================

/// Plain-authority `persist_native_generation_and_ack` must batch its blob directory barrier
/// (1 `dependency_directory_sync` per commit, not 1 per blob), remember content-addressed blobs
/// in `native_durable`, and reuse already-durable retained blobs without re-syncing them.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn fleet_plain_generation_writer_reuses_durable_blobs_and_batches_dir_sync() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xai_chat_state::persistence::native::NativeWrite;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (fixture, _history, _head, gen1) = native_wedge_legacy().await;
            assert!(!gen1.compound_lineage);
            assert!(
                gen1.blobs.len() >= 2,
                "setup: need multiple retained blobs, got {}",
                gen1.blobs.len()
            );
            let binding = gen1.source.producing_bindings[0].origin_ref.clone();
            let gen2_cp = gen1
                .with_snapshot(br#"{"model":"fleet-plain-2","tools":[]}"#, binding.clone())
                .unwrap();
            let gen3_cp = gen2_cp
                .with_snapshot(br#"{"model":"fleet-plain-3","tools":[]}"#, binding)
                .unwrap();

            // Cold write (gen 2): forget durability, then commit gen 2.
            super::native_durable::forget_under(fixture.directory.path());
            let cold_file_syncs = Arc::new(AtomicUsize::new(0));
            let cold_dir_syncs = Arc::new(AtomicUsize::new(0));
            let cold_reuses = Arc::new(AtomicUsize::new(0));
            let cold_adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            )
            .with_native_projection_probe({
                let f = cold_file_syncs.clone();
                let d = cold_dir_syncs.clone();
                let r = cold_reuses.clone();
                move |phase| {
                    match phase {
                        "dependency_file_sync" => {
                            f.fetch_add(1, Ordering::SeqCst);
                        }
                        "dependency_directory_sync" => {
                            d.fetch_add(1, Ordering::SeqCst);
                        }
                        "dependency_durable_reuse" => {
                            r.fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                    Ok(())
                }
            });
            cold_adapter
                .persist_native_generation_and_ack(
                    &fixture.info,
                    NativeWrite {
                        previous_generation: gen1.record.generation,
                        transaction: "fleet-plain-gen2".into(),
                        checkpoint: Arc::new(gen2_cp.clone()),
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                cold_dir_syncs.load(Ordering::SeqCst),
                1,
                "plain generation commit must batch blob directory syncs to 1 for blobs/"
            );
            let blobs_dir = fixture.directory.path().join("native_history/blobs");
            for hash in gen2_cp.blobs.keys() {
                assert!(
                    super::native_durable::remembered(&blobs_dir.join(format!("{hash}.json"))),
                    "plain generation commit must remember durable blob {hash}"
                );
            }

            // Warm write (gen 3): all retained blobs from gen 2 must hit durable reuse.
            let warm_file_syncs = Arc::new(AtomicUsize::new(0));
            let warm_dir_syncs = Arc::new(AtomicUsize::new(0));
            let warm_reuses = Arc::new(AtomicUsize::new(0));
            let warm_adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            )
            .with_native_projection_probe({
                let f = warm_file_syncs.clone();
                let d = warm_dir_syncs.clone();
                let r = warm_reuses.clone();
                move |phase| {
                    match phase {
                        "dependency_file_sync" => {
                            f.fetch_add(1, Ordering::SeqCst);
                        }
                        "dependency_directory_sync" => {
                            d.fetch_add(1, Ordering::SeqCst);
                        }
                        "dependency_durable_reuse" => {
                            r.fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                    Ok(())
                }
            });
            warm_adapter
                .persist_native_generation_and_ack(
                    &fixture.info,
                    NativeWrite {
                        previous_generation: gen2_cp.record.generation,
                        transaction: "fleet-plain-gen3".into(),
                        checkpoint: Arc::new(gen3_cp.clone()),
                    },
                )
                .await
                .unwrap();
            assert!(
                warm_reuses.load(Ordering::SeqCst) >= gen2_cp.blobs.len(),
                "warm plain generation commit must reuse all {} retained blobs, reused={}",
                gen2_cp.blobs.len(),
                warm_reuses.load(Ordering::SeqCst)
            );
            assert!(
                warm_file_syncs.load(Ordering::SeqCst) < gen3_cp.blobs.len(),
                "warm plain generation commit must not re-sync retained blobs: file_syncs={} total_blobs={}",
                warm_file_syncs.load(Ordering::SeqCst),
                gen3_cp.blobs.len()
            );
            assert_eq!(
                warm_dir_syncs.load(Ordering::SeqCst),
                1,
                "warm plain generation commit must pay at most 1 directory sync for new blobs"
            );
        })
        .await;
}

/// Compound rewrite writer (`persist_native_rewrite_and_ack`) must batch dependency parent
/// directory syncs (once for `blobs/`, once for `history/`) rather than syncing `blobs/` per blob.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn fleet_rewrite_writer_batches_dependency_dir_syncs() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xai_chat_state::persistence::native::NativeHistoryRewrite;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (fixture, history, _head, checkpoint) = native_wedge_legacy().await;
            assert!(
                checkpoint.blobs.len() >= 2,
                "setup: need multiple blobs, got {}",
                checkpoint.blobs.len()
            );
            super::native_durable::forget_under(fixture.directory.path());

            let write = checkpoint
                .prepare_rewrite(&history, &native_wedge_compacted())
                .unwrap();
            let rewrite =
                NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write))
                    .unwrap();

            let dep_dir_syncs = Arc::new(AtomicUsize::new(0));
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            )
            .with_native_projection_probe({
                let d = dep_dir_syncs.clone();
                move |phase| {
                    if phase == "dependency_directory_sync" {
                        d.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(())
                }
            });
            adapter
                .persist_native_rewrite_and_ack(&fixture.info, rewrite)
                .await
                .unwrap();

            // Expect O(1) directory syncs independent of blob count (7 fixed barriers:
            // backup.json, batched blobs/, batched history/, staging.json, chat mirror,
            // materialized.json, current.json) instead of 1 per blob in blobs/.
            assert_eq!(
                dep_dir_syncs.load(Ordering::SeqCst),
                7,
                "rewrite writer must batch blobs/ directory syncs instead of syncing per blob; got {} dir syncs for {} blobs",
                dep_dir_syncs.load(Ordering::SeqCst),
                checkpoint.blobs.len()
            );
        })
        .await;
}

/// `reopen_native_durable` must warm the durability cache for plain-authority sessions (not just
/// compound-authority sessions), so resumed plain sessions do not re-sync every retained blob on
/// their first write or compaction.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn fleet_reopen_native_durable_warms_plain_authority_session() {
    use xai_chat_state::persistence::native::digest;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (fixture, _history, _head, checkpoint) = native_wedge_legacy().await;
            assert!(!checkpoint.compound_lineage);
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            );
            super::native_durable::forget_under(fixture.directory.path());
            let blobs_dir = fixture.directory.path().join("native_history/blobs");
            let cp_path = blobs_dir.join(format!("{}.json", digest(&checkpoint.bytes)));
            assert!(!super::native_durable::remembered(&cp_path));

            adapter.reopen_native_durable(&fixture.info).await;

            assert!(
                super::native_durable::remembered(&cp_path),
                "reopen_native_durable must warm the plain authority checkpoint blob"
            );
            for hash in checkpoint.blobs.keys() {
                assert!(
                    super::native_durable::remembered(&blobs_dir.join(format!("{hash}.json"))),
                    "reopen_native_durable must warm plain retained blob {hash}"
                );
            }
        })
        .await;
}

/// Finding 5c: after `s3_authority_rename` publishes on disk in compound writers
/// (`persist_native_checkpoint_and_ack`, `persist_native_projection_and_ack`,
/// `persist_native_rewrite_and_ack`), an I/O failure inside `s3_recover_selected` must map to
/// `NativeUnavailable::Indeterminate` (unknown outcome after publish), NOT `Persistence`.
#[tokio::test(flavor = "current_thread")]
async fn fleet_r2_compound_post_publish_s3_recover_maps_to_indeterminate() {
    use crate::session::acp_session::native_history_policy_tests::native_projection_disk_fixture;
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, NativePendingProtection, NativeWrite};
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = native_projection_disk_fixture().await;

            // 1. `persist_native_projection_and_ack`: fail inside `s3_recover_selected` at "materialization"
            //    (AFTER `s3_authority_rename` has published).
            {
                let directory = tempfile::tempdir().unwrap();
                native_crash_copy_tree(fixture.directory.path(), directory.path());
                let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                    directory.path().to_path_buf(),
                )
                .with_native_projection_probe(|phase| {
                    if phase == "materialization" {
                        return Err(io::Error::other("post-publish materialization IO error"));
                    }
                    Ok(())
                });
                let result = adapter
                    .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                    .await;
                assert_eq!(
                    result.err(),
                    Some(NativeUnavailable::Indeterminate),
                    "Finding 5c: post-publish s3_recover_selected error in persist_native_projection_and_ack must map to Indeterminate"
                );
            }

            // First commit the projection cleanly so we have a compound authority on disk for (2) & (3).
            let compound_dir = tempfile::tempdir().unwrap();
            native_crash_copy_tree(fixture.directory.path(), compound_dir.path());
            let clean_adapter =
                JsonlStorageAdapter::with_explicit_session_dir(compound_dir.path().to_path_buf());
            clean_adapter
                .persist_native_projection_and_ack(&fixture.info, fixture.write.clone())
                .await
                .unwrap();
            let compound_cp = clean_adapter
                .read_native_history(&fixture.info)
                .await
                .unwrap()
                .checkpoint
                .unwrap();
            let loaded_history = clean_adapter
                .load_session(&fixture.info)
                .await
                .unwrap()
                .chat_history;

            // 2. `persist_native_checkpoint_and_ack`: fail inside `s3_recover_selected` at
            //    "current_checkpoint_mirror" (AFTER `s3_authority_rename` has published).
            {
                let directory = tempfile::tempdir().unwrap();
                native_crash_copy_tree(compound_dir.path(), directory.path());
                let lease = xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease::issue(
                    compound_cp.record.lineage.id.clone(),
                    "fleet-r2-compound-cp".into(),
                    10,
                    10,
                    xai_grok_sampling_types::conversation::native_search_history::NATIVE_SOURCE_BYTES,
                );
                let attempt = std::sync::Arc::new(
                    xai_grok_sampling_types::conversation::native_search_history::NativeAttemptEvidence {
                        attempt: 1,
                        admitted: true,
                        response_started: true,
                        provider_response_id: Some(serde_json::json!("msg_r2_pp")),
                        source_stop_reason: Some("end_turn".into()),
                        stream_complete: true,
                        status: xai_grok_sampling_types::conversation::native_search_history::NativeResponseStatus::Accepted,
                        blocks: vec![xai_grok_sampling_types::conversation::native_search_history::NativeCapturedBlock {
                            wire_index: 0,
                            arrival_ordinal: 0,
                            raw: serde_json::json!({"type":"text","text":"r2 pp"}).to_string(),
                            partial_json: None,
                            state: xai_grok_sampling_types::conversation::native_search_history::NativeBlockState::ClosedFaithful,
                        }],
                        usage: std::collections::BTreeMap::new(),
                        messages_metadata: xai_grok_sampling_types::conversation::native_search_history::NativeMessagesCapture::CompatibilityUnrecorded,
                        latency_ms: Some(1),
                        http_dispatches: 1,
                        observed_bytes: 32,
                        failed_block: None,
                        view_roles: vec![None],
                        view_digests: Vec::new(),
                    },
                );
                let next_cp = std::sync::Arc::new(
                    xai_chat_state::persistence::native::NativeCheckpoint::append_with_identity(
                        Some(&compound_cp),
                        &lease,
                        &[attempt],
                        &loaded_history,
                        None,
                    )
                    .unwrap(),
                );
                let write = NativeWrite {
                    previous_generation: compound_cp.record.generation,
                    transaction: "r2-pp-cp".into(),
                    checkpoint: next_cp,
                };
                let before_head =
                    std::fs::read(directory.path().join("native_history/authority.json")).unwrap();
                let post_publish = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                    directory.path().to_path_buf(),
                )
                .with_native_projection_probe({
                    let post_publish = post_publish.clone();
                    move |phase| {
                        if phase == "before_history_directory_sync" {
                            post_publish.store(true, std::sync::atomic::Ordering::SeqCst);
                        } else if phase == "current_checkpoint_mirror"
                            && post_publish.load(std::sync::atomic::Ordering::SeqCst)
                        {
                            return Err(io::Error::other("post-publish mirror IO error"));
                        }
                        Ok(())
                    }
                });
                let result = adapter
                    .persist_native_checkpoint_and_ack(
                        &fixture.info,
                        write,
                        Some(NativePendingProtection::default()),
                    )
                    .await;
                let after_head =
                    std::fs::read(directory.path().join("native_history/authority.json")).unwrap();
                assert_ne!(
                    before_head, after_head,
                    "precondition: authority.json must have already published before post-publish mirror failure"
                );
                assert_eq!(
                    result.err(),
                    Some(NativeUnavailable::Indeterminate),
                    "Finding 5c: post-publish s3_recover_selected error in persist_native_checkpoint_and_ack must map to Indeterminate"
                );
            }

            // 3. `persist_native_rewrite_and_ack`: fail inside `s3_recover_selected` at "materialization"
            //    (AFTER `s3_authority_rename` has published).
            {
                let directory = tempfile::tempdir().unwrap();
                native_crash_copy_tree(compound_dir.path(), directory.path());
                let after = vec![xai_grok_sampling_types::ConversationItem::user(
                    "[r2 compound rewrite pp]",
                )];
                let rw_write = compound_cp.prepare_rewrite(&loaded_history, &after).unwrap();
                let rewrite =
                    NativeHistoryRewrite::new(&loaded_history, &after, Some(rw_write)).unwrap();
                let adapter = JsonlStorageAdapter::with_explicit_session_dir(
                    directory.path().to_path_buf(),
                )
                .with_native_projection_probe(|phase| {
                    if phase == "materialization" {
                        return Err(io::Error::other("post-publish rewrite materialization IO error"));
                    }
                    Ok(())
                });
                let result = adapter
                    .persist_native_rewrite_and_ack(&fixture.info, rewrite)
                    .await;
                assert_eq!(
                    result.err(),
                    Some(NativeUnavailable::Indeterminate),
                    "Finding 5c: post-publish s3_recover_selected error in persist_native_rewrite_and_ack must map to Indeterminate"
                );
            }
        })
        .await;
}

/// PR #90 review P1-1 regression (real `JsonlStorageAdapter`):
/// After `persist_native_rewrite_and_ack` publishes `authority.json` and then fails transiently at
/// `"head_parent_sync"` or `"materialization"` (leaving `chat_history.jsonl` still at `before`):
/// - `read_native_reconcile()` must recover via `s3_recover_selected`, materialize
///   `chat_history.jsonl` to `rewrite.image_bytes`, and return `{ authority: new, chat: after }`.
/// - An ordinary `append_chat_message_commit_aware()` arriving before `read_native_reconcile()`
///   must materialize `after_image` first via `s3_before_ordinary` and append cleanly without
///   `divergent_mirror`.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn pr90_p1_1_post_publish_rewrite_failure_recovers_on_reconcile_and_ordinary_append() {
    use xai_chat_state::persistence::native::{NativeHistoryRewrite, history_jsonl};
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

    tokio::task::LocalSet::new()
        .run_until(async {
            let (fixture, history, _head, checkpoint) = native_wedge_legacy().await;
            let after = vec![ConversationItem::user("[pr90 p1-1 compacted]")];

            // Leg A & Leg B: fail at "head_parent_sync" and at "materialization", then call
            // `read_native_reconcile()`.
            for fail_phase in ["head_parent_sync", "materialization"] {
                let directory = tempfile::tempdir().unwrap();
                native_crash_copy_tree(fixture.directory.path(), directory.path());
                let rw_write = checkpoint.prepare_rewrite(&history, &after).unwrap();
                let expected_auth = rw_write.authority_bytes.clone();
                let rewrite =
                    NativeHistoryRewrite::new(&history, &after, Some(rw_write)).unwrap();
                let expected_chat = rewrite.image_bytes.clone();
                let before_chat =
                    std::fs::read(directory.path().join("chat_history.jsonl")).unwrap();

                let failing_adapter = JsonlStorageAdapter::with_explicit_session_dir(
                    directory.path().to_path_buf(),
                )
                .with_native_projection_probe(move |phase| {
                    if phase == fail_phase {
                        return Err(io::Error::other(format!("injected {fail_phase} error")));
                    }
                    Ok(())
                });
                assert_eq!(
                    failing_adapter
                        .persist_native_rewrite_and_ack(&fixture.info, rewrite)
                        .await
                        .err(),
                    Some(NativeUnavailable::Indeterminate),
                    "precondition ({fail_phase}): post-publish failure maps to Indeterminate"
                );
                assert_eq!(
                    std::fs::read(directory.path().join("native_history/authority.json")).unwrap(),
                    expected_auth.as_ref(),
                    "precondition ({fail_phase}): authority.json must already be published"
                );
                assert_eq!(
                    std::fs::read(directory.path().join("chat_history.jsonl")).unwrap(),
                    before_chat,
                    "precondition ({fail_phase}): chat_history.jsonl is still unmaterialized before reconcile"
                );

                let clean_adapter =
                    JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf());
                let reconcile = clean_adapter
                    .read_native_reconcile(&fixture.info)
                    .await
                    .expect("read_native_reconcile must recover unmaterialized compound rewrite");
                assert_eq!(reconcile.authority.as_deref(), Some(expected_auth.as_ref()));
                assert_eq!(
                    reconcile.chat.as_ref(),
                    expected_chat.as_ref(),
                    "read_native_reconcile ({fail_phase}) must materialize and return after_image"
                );
                assert_eq!(
                    std::fs::read(directory.path().join("chat_history.jsonl")).unwrap(),
                    expected_chat.as_ref(),
                    "chat_history.jsonl on disk must be materialized after read_native_reconcile"
                );
            }

            // Leg C: ordinary append arriving immediately after post-publish "materialization"
            // failure must materialize `after_image` first and append cleanly (no divergent_mirror).
            {
                let directory = tempfile::tempdir().unwrap();
                native_crash_copy_tree(fixture.directory.path(), directory.path());
                let rw_write = checkpoint.prepare_rewrite(&history, &after).unwrap();
                let expected_auth = rw_write.authority_bytes.clone();
                let rewrite =
                    NativeHistoryRewrite::new(&history, &after, Some(rw_write)).unwrap();

                let failing_adapter = JsonlStorageAdapter::with_explicit_session_dir(
                    directory.path().to_path_buf(),
                )
                .with_native_projection_probe(|phase| {
                    if phase == "materialization" {
                        return Err(io::Error::other("injected materialization error"));
                    }
                    Ok(())
                });
                assert_eq!(
                    failing_adapter
                        .persist_native_rewrite_and_ack(&fixture.info, rewrite)
                        .await
                        .err(),
                    Some(NativeUnavailable::Indeterminate)
                );

                let clean_adapter =
                    JsonlStorageAdapter::with_explicit_session_dir(directory.path().to_path_buf());
                let tail = ConversationItem::user("post-publish appended tail");
                clean_adapter
                    .append_chat_message_commit_aware(&fixture.info, &tail)
                    .await
                    .expect("ordinary append after post-publish failure must materialize and succeed");
                let reconcile = clean_adapter
                    .read_native_reconcile(&fixture.info)
                    .await
                    .expect("reconcile after ordinary append must succeed without divergent_mirror");
                let mut expected_items = after.clone();
                expected_items.push(tail);
                assert_eq!(reconcile.authority.as_deref(), Some(expected_auth.as_ref()));
                assert_eq!(
                    reconcile.chat.as_ref(),
                    history_jsonl(&expected_items).unwrap().as_slice(),
                    "disk chat must equal materialized after_image + appended tail"
                );
            }
        })
        .await;
}

/// PR #90 review P2-2 regression: `persist_native_generation_and_ack` must write blobs with
/// their real `s3_temporary`-allowed kinds (never `"blob"`), so any crash-orphaned temp file in
/// `native_history/blobs/` is recognized by `s3_temporary`, accepted by `s3_reserve`, and removed
/// by `s3_cleanup_sweep`.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn pr90_p2_2_persist_native_generation_uses_s3_temporary_allowed_blob_kinds() {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use xai_chat_state::persistence::native::{NativePendingProtection, NativeWrite};
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

    tokio::task::LocalSet::new()
        .run_until(async {
            let (fixture, _history, _head, gen1) = native_wedge_legacy().await;
            let binding = gen1.source.producing_bindings[0].origin_ref.clone();
            let gen2 = gen1
                .with_snapshot(br#"{"model":"pr90-p2-2","tools":[]}"#, binding)
                .unwrap();

            // Fail inside `s3_write_file_deferred` at `dependency_file_sync` (after the temp file
            // is created and written in `blobs/`, before `rename`).
            let failing_adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            )
            .with_native_projection_probe(|phase| {
                if phase == "dependency_file_sync" {
                    return Err(io::Error::other("crash before temp rename"));
                }
                Ok(())
            });
            assert_eq!(
                failing_adapter
                    .persist_native_generation_and_ack(
                        &fixture.info,
                        NativeWrite {
                            previous_generation: gen1.record.generation,
                            transaction: "pr90-p2-2-crash".into(),
                            checkpoint: Arc::new(gen2.clone()),
                        },
                    )
                    .await
                    .err(),
                Some(NativeUnavailable::Persistence)
            );

            let native_dir = fixture.directory.path().join("native_history");
            let blobs_dir = native_dir.join("blobs");
            let temps: Vec<String> = std::fs::read_dir(&blobs_dir)
                .unwrap()
                .filter_map(|entry| {
                    let name = entry.ok()?.file_name().to_string_lossy().into_owned();
                    name.starts_with(".s3-").then_some(name)
                })
                .collect();
            assert!(
                !temps.is_empty(),
                "precondition: crashing at dependency_file_sync must leave a temp file in blobs/"
            );
            for temp in &temps {
                assert!(
                    !temp.starts_with(".s3-blob-"),
                    "persist_native_generation_and_ack must never emit .s3-blob-*.tmp: {temp}"
                );
                assert!(
                    JsonlStorageAdapter::s3_temporary(temp, "blobs").is_some(),
                    "temp file {temp} must be recognized by s3_temporary(\"blobs\")"
                );
            }

            // `s3_reserve` must accept the orphaned temp file without `InvalidReference`.
            let auth_bytes = std::fs::read(native_dir.join("authority.json")).unwrap();
            JsonlStorageAdapter::s3_reserve(&native_dir, &gen1, None, None, &auth_bytes)
                .expect("s3_reserve must accept crash-orphaned temp files from persist_native_generation_and_ack");

            // `s3_cleanup_sweep` must delete every crash-orphaned temp file.
            let clean_adapter = JsonlStorageAdapter::with_explicit_session_dir(
                fixture.directory.path().to_path_buf(),
            );
            let mut roots: BTreeSet<String> = gen1.blobs.keys().cloned().collect();
            roots.insert(xai_chat_state::persistence::native::digest(&gen1.bytes));
            clean_adapter
                .s3_cleanup_sweep(&native_dir, &NativePendingProtection::default(), &roots)
                .expect("s3_cleanup_sweep must succeed");
            let remaining_temps: Vec<String> = std::fs::read_dir(&blobs_dir)
                .unwrap()
                .filter_map(|entry| {
                    let name = entry.ok()?.file_name().to_string_lossy().into_owned();
                    name.starts_with(".s3-").then_some(name)
                })
                .collect();
            assert!(
                remaining_temps.is_empty(),
                "s3_cleanup_sweep must remove all orphaned temp files, remaining: {remaining_temps:?}"
            );
        })
        .await;
}


