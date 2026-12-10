
/// formal probe (local only): durable_quarantine over a torn target. An older quarantine of other
/// bytes sits at `.jsonl.corrupt`, and a crash after create_new and before the fsync left the
/// digest-named copy empty. Every later lossy load of the same bytes finds that copy, which
/// differs, so the load carries no pin and every rewrite of the file stays refused.
#[tokio::test(flavor = "current_thread")]
async fn formal_probe_quarantine_torn_digest_copy_leaves_no_pin() {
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
        std::fs::write(chat.with_extension("jsonl.corrupt"), b"an older quarantine of other bytes\n").unwrap();
        let named = chat.with_extension(format!("jsonl.corrupt.{}", &digest(&raw)[..16]));
        std::fs::write(&named, b"").unwrap();
        for attempt in 0..2 {
            let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
            let full = reader.load_session(&fixture.info).await.unwrap();
            assert!(full.chat_pin.is_none(), "load {attempt}: a pin over an undurable quarantine");
            assert_eq!(std::fs::read(&named).unwrap(), b"", "load {attempt}: the torn copy was repaired");
        }
        // Control: without the older `.jsonl.corrupt` the same bytes quarantine and pin.
        std::fs::remove_file(chat.with_extension("jsonl.corrupt")).unwrap();
        let reader = JsonlStorageAdapter::with_explicit_session_dir(fixture.directory.path().to_path_buf());
        let full = reader.load_session(&fixture.info).await.unwrap();
        assert!(full.chat_pin.is_some(), "control: the quarantine and the pin");
    }).await;
}
