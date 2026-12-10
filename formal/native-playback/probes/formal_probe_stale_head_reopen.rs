
/// formal probe (appended locally to the PR 51 test file for a run; not part of PR 51): a session whose legacy head is already stale (an
/// unguarded plain write moved the chat file), reopened: bootstrap's read is StaleHistory, so
/// memory holds no checkpoint and routes its rewrite plain with over_known_checkpoint = false.
#[test]
fn formal_probe_stale_head_reopen_plain_rewrite() {
    n15_local(async {
        use crate::session::storage::StorageAdapter;
        let (fixture, legacy) = n15w_legacy_fixture().await;
        let stale = vec![ConversationItem::user("formal unguarded plain write")];
        std::fs::write(n15_chat_file(&fixture), n15_jsonl(&stale)).unwrap();
        let info = fixture.session.actor.session_info.clone();
        let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
            fixture.directory.path().to_path_buf(),
        );
        let read = adapter.read_native_history(&info).await;
        eprintln!("FORMAL-PROBE read_native_history on the stale head: {:?}", read.as_ref().map(|_| ()));
        let compacted = vec![ConversationItem::user("formal compacted")];
        let result = n15_plain_rewrite(&fixture, &stale, &compacted).await;
        eprintln!("FORMAL-PROBE plain rewrite (no known checkpoint) over the stale head: {result:?}");
        let authority = std::fs::read(n15_native_history_dir(fixture.directory.path()).join("authority.json")).unwrap();
        eprintln!("FORMAL-PROBE authority unchanged: {}", authority == legacy);
        eprintln!("FORMAL-PROBE chat is compacted: {}", n15_chat_bytes(&fixture) == n15_jsonl(&compacted));
    });
}

/// formal probe (appended locally; not part of PR 51): the same stale head, the rewrite marked over_known_checkpoint
/// (what el_stale / stalehead would admit).
#[test]
fn formal_probe_stale_head_reopen_plain_rewrite_known() {
    n15_local(async {
        let (fixture, _legacy) = n15w_legacy_fixture().await;
        let stale = vec![ConversationItem::user("formal unguarded plain write")];
        std::fs::write(n15_chat_file(&fixture), n15_jsonl(&stale)).unwrap();
        let compacted = vec![ConversationItem::user("formal compacted")];
        let rewrite = xai_chat_state::persistence::native::NativeHistoryRewrite::new(&stale, &compacted, None)
            .unwrap()
            .over_known_checkpoint();
        let (respond_to, reply) = tokio::sync::oneshot::channel();
        fixture.fifo_sender().send(PersistenceMsg::PersistNativeRewriteAndAck { rewrite, respond_to }).unwrap();
        let result = reply.await.unwrap();
        eprintln!("FORMAL-PROBE plain rewrite (known checkpoint) over the stale head: {result:?}");
        eprintln!("FORMAL-PROBE chat is compacted: {}", n15_chat_bytes(&fixture) == n15_jsonl(&compacted));
    });
}
