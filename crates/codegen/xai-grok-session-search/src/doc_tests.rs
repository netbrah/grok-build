use super::*;

fn test_session(session_id: &str, cwd: &str, title: &str) -> IndexableSession {
    IndexableSession {
        session_id: session_id.to_string(),
        cwd: cwd.to_string(),
        updated_at_unix: 1_700_000_000,
        title: title.to_string(),
        session_dir: None,
    }
}

#[test]
fn test_build_session_doc_hashes_content() {
    let session = test_session("test-session", "/workspace", "My session title");

    let doc = build_session_doc(&session, "prompt text".to_string());
    assert_eq!(doc.session_id, "test-session");
    assert_eq!(doc.title, "My session title");
    assert_eq!(doc.content, "prompt text");
    assert!(!doc.content_hash.is_empty());

    // The same content and title produce the same hash
    let doc2 = build_session_doc(&session, "prompt text".to_string());
    assert_eq!(doc.content_hash, doc2.content_hash);
}

#[test]
fn test_build_session_doc_title_change_changes_hash() {
    let old = test_session("s1", "/workspace", "Old title");
    let new = test_session("s1", "/workspace", "New title");
    let content = "same prompt text".to_string();

    let doc_old = build_session_doc(&old, content.clone());
    let doc_new = build_session_doc(&new, content);

    assert_ne!(
        doc_old.content_hash, doc_new.content_hash,
        "title change must produce a different hash so dedup doesn't skip the upsert"
    );
}

#[test]
fn logical_size_is_inclusive() {
    assert!(!should_skip_session(0, 100));
    assert!(!should_skip_session(1024, 1024));
    assert!(should_skip_session(1025, 1024));
}

#[test]
fn stale_cut_cannot_replace_or_resurrect_a_session() {
    let temp = tempfile::tempdir().unwrap();
    let index = SessionSearchIndex::open_or_create(&temp.path().join("search.sqlite")).unwrap();
    let session = test_session("s1", "/ws", "title");
    let snapshot = |text: &str, current: bool| crate::SessionContent {
        session: session.clone(),
        text: text.into(),
        logical_bytes: text.len() as u64,
        is_current: Box::new(move || current),
    };
    let old = snapshot("first", true);
    let new = snapshot("other", true);
    let stale = snapshot("first", false);
    let apply = |input| upsert_snapshot(&index, input).unwrap();
    assert!(matches!(apply(&old), UpsertOutcome::Indexed { .. }));
    assert!(matches!(apply(&new), UpsertOutcome::Indexed { .. }));
    assert!(matches!(apply(&new), UpsertOutcome::Unchanged { .. }));
    assert!(matches!(apply(&stale), UpsertOutcome::Stale));
    assert!(
        index
            .query("first", None, 10, 0, false)
            .unwrap()
            .results
            .is_empty()
    );
    assert_eq!(
        index
            .query("other", None, 10, 0, false)
            .unwrap()
            .results
            .len(),
        1
    );
    index.delete_doc("s1").unwrap();
    assert!(matches!(apply(&stale), UpsertOutcome::Stale));
    assert!(index.get_content_hash("s1").unwrap().is_none());
}

#[test]
fn unchanged_text_keeps_cwd_and_recency_in_sync() {
    let temp = tempfile::tempdir().unwrap();
    let index = SessionSearchIndex::open_or_create(&temp.path().join("search.sqlite")).unwrap();
    let mut snapshot = crate::SessionContent {
        session: test_session("s1", "/previous", "title"),
        text: "body".into(),
        logical_bytes: 4,
        is_current: Box::new(|| true),
    };
    upsert_snapshot(&index, &snapshot).unwrap();
    snapshot.session.cwd = "/moved".into();
    snapshot.session.updated_at_unix += 1;
    assert!(matches!(
        upsert_snapshot(&index, &snapshot).unwrap(),
        UpsertOutcome::Indexed { .. }
    ));
    let hits = index.query("body", None, 10, 0, false).unwrap().results;
    let [hit] = hits.as_slice() else {
        panic!("one matching session")
    };
    assert_eq!(hit.cwd, snapshot.session.cwd);
    assert_eq!(hit.updated_at_unix, snapshot.session.updated_at_unix);
}
