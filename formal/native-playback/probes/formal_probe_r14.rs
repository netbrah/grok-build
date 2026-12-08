
/// formal probe (appended locally to the PR 51 test file for a run; not part of PR 51): R14 under the first compound.
async fn formal_probe_r14(strip: bool) {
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
    let live = session.actor.chat_state_handle.read_native_history().await;
    let Ok(live) = live else { eprintln!("FORMAL-R14 strip={strip}: live read Err {:?}", live.err()); return; };
    let live = live.checkpoint.unwrap();
    let digest = |item: &ConversationItem| xai_chat_state::persistence::native::history_boundary(std::slice::from_ref(item)).unwrap().digest;
    let changed: Vec<usize> = (0..before.len()).filter(|i| actual.get(*i).map(digest) != Some(digest(&before[*i]))).collect();
    let mut bad = 0; let mut on_changed = 0;
    for link in &live.active.view_links {
        let i = link.view_item.unwrap() as usize;
        if actual.get(i).map(digest) != link.view_digest { bad += 1; }
        if before.get(i).map(digest) != actual.get(i).map(digest) { on_changed += 1; }
    }
    let source_only = live.ledger.accounting.iter().filter(|l| l.role == "SourceOnly").count();
    let old_source_only = checkpoint.ledger.accounting.iter().filter(|l| l.role == "SourceOnly").count();
    let kind = serde_json::from_slice::<serde_json::Value>(&std::fs::read(directory.join("authority.json")).unwrap()).unwrap()["record_kind"].clone();
    eprintln!("FORMAL-R14 strip={strip}: gen {}->{}, authority record_kind {kind}, live matches actual {:?}, old matches actual {:?}, active links {}->{}, SourceOnly {}->{}, links with a wrong digest {bad}, links on a changed index {on_changed}, changed indices {:?}, count {count}",
        checkpoint.record.generation, live.record.generation, live.matches_history(&actual).is_ok(), checkpoint.matches_history(&actual).is_ok(),
        checkpoint.active.view_links.len(), live.active.view_links.len(), old_source_only, source_only, changed);
    let _ = (&info, &adapter, &blobs, &authority, &current, NativeUnavailable::StaleHistory);
}

#[tokio::test(flavor = "current_thread")]
async fn formal_probe_r14_rewrite() { tokio::task::LocalSet::new().run_until(formal_probe_r14(false)).await; }

#[tokio::test(flavor = "current_thread")]
async fn formal_probe_r14_strip() { tokio::task::LocalSet::new().run_until(formal_probe_r14(true)).await; }
