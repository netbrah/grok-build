
// ---- formal probes (local only, not pushed): M50 distinguishing inputs ----

/// A foreign re-serialization that normalizes to the same items: the first `before` check
/// refuses it as stale; without it the re-derived commit refuses it as InvalidReference.
#[tokio::test(flavor = "current_thread")]
async fn formal_probe_m50_reserialized_chat_refuses_as_stale() {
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

/// The chat file replaced by a symlink to the bytes memory loaded: the nofollow `before` check
/// refuses before any native file is written.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn formal_probe_m50_symlinked_chat_writes_no_native_file() {
    use xai_chat_state::persistence::native::NativeHistoryRewrite;
    tokio::task::LocalSet::new().run_until(async {
        let (fixture, history, head, checkpoint) = native_wedge_legacy().await;
        let chat = fixture.directory.path().join("chat_history.jsonl");
        let write = checkpoint.prepare_rewrite(&history, &native_wedge_compacted()).unwrap();
        let rewrite = NativeHistoryRewrite::new(&history, &native_wedge_compacted(), Some(write)).unwrap();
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
        let copy = fixture.directory.path().join("formal_probe_chat_copy.jsonl");
        std::fs::write(&copy, &loaded).unwrap();
        std::fs::remove_file(&chat).unwrap();
        std::os::unix::fs::symlink(&copy, &chat).unwrap();
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let result = adapter.persist_native_rewrite_and_ack(&fixture.info, rewrite).await;
        assert!(result.is_err(), "a compound over a symlinked chat file: {result:?}");
        assert_eq!(std::fs::read(fixture.directory.path().join("native_history/authority.json")).unwrap(), head);
        assert_eq!(native_files(), untouched, "a refused compound wrote native files");
    }).await;
}
