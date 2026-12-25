use super::*;
use crate::session::{
    info::Info,
    persistence::default_model_id,
    storage::{JsonlStorageAdapter, StorageAdapter, to_jsonl_bytes},
};
use agent_client_protocol::SessionId;
use std::fs;
use std::sync::{Arc, Mutex};
use xai_grok_session_kernel::frame::{INLINE_LIMIT, JournalEntryKind as Entry};

fn info(id: &str) -> Info {
    Info {
        id: SessionId::new(id.to_owned()),
        cwd: "/workspace".into(),
    }
}

fn summary(id: &str) -> Summary {
    Summary::new(&info(id), default_model_id()).unwrap()
}

fn seed(dir: &Path, id: &str) -> Arc<Mutex<Journal>> {
    let writer = Journal::acquire(dir).unwrap();
    writer
        .lock()
        .unwrap()
        .write(
            FactKind::Metadata,
            serde_json::to_vec(&summary(id)).unwrap(),
        )
        .unwrap();
    writer
}

#[tokio::test]
async fn contract_is_the_first_payload_and_retry_keeps_the_original_cut() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("child");
    let writer = Journal::acquire(&root).unwrap();
    let data = br#"{"child":"child","attempt":"one"}"#.to_vec();
    let cut = child::create(&root, data.clone(), None).await.unwrap();
    assert_eq!(cut.accepted_through_seq, 2);
    assert!(!root.join(SUMMARY_FILE).exists());
    let disk = recovery::scan(&root).unwrap();
    assert_eq!(disk.frames.len(), 2);
    assert!(matches!(disk.frames[0].entry(), Entry::LeaseAcquired(_)));
    assert!(matches!(disk.frames[1].entry(), Entry::Standalone));
    let Operation::V1 { facts, .. } = disk.frames[1].operation().unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].kind, FactKind::ChildContract);
    assert_eq!(cas::resolve(&root, &facts[0].payload).unwrap(), data);
    writer
        .lock()
        .unwrap()
        .write(
            FactKind::Metadata,
            serde_json::to_vec(&summary("child")).unwrap(),
        )
        .unwrap();
    let terminal = vec![b'x'; INLINE_LIMIT + 1];
    let id = "worker/child/one/terminal";
    let terminal_cut = child::record(&root, id, terminal.clone()).await.unwrap();
    assert!(terminal_cut.accepted_through_seq > cut.accepted_through_seq);
    drop(writer);
    assert_eq!(child::contract(&root).await.unwrap(), (data.clone(), cut));
    assert_eq!(child::create(&root, data, None).await.unwrap(), cut);
    assert!(
        child::create(&root, b"conflict".to_vec(), None)
            .await
            .is_err()
    );
    assert_eq!(
        child::record(&root, id, terminal.clone()).await.unwrap(),
        terminal_cut
    );
    assert!(
        child::record(&root, id, b"conflict".to_vec())
            .await
            .is_err()
    );
    assert_eq!(
        child::receipt_with_cut(&root, id).await.unwrap(),
        Some((terminal.clone(), terminal_cut))
    );
    assert_eq!(
        child::receipt_sync(&root, id).unwrap(),
        Some(terminal.clone())
    );
    assert_eq!(child::receipt(&root, "missing").await.unwrap(), None);
    assert_eq!(
        child::receipts(&root).await.unwrap(),
        vec![(id.to_owned(), terminal)]
    );
    assert!(
        SessionTranscriptReader::open(&root)
            .unwrap()
            .read_spill(id)
            .is_err()
    );
}

#[tokio::test]
async fn lease_only_and_late_contracts_are_not_admissions() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("orphan");
    assert!(child::record(&root, "receipt", vec![1]).await.is_err());
    assert!(!root.exists());
    drop(Journal::acquire(&root).unwrap());
    assert!(child::contract(&root).await.is_err());
    assert!(child::create(&root, b"late".to_vec(), None).await.is_err());
    let root = home.path().join("late");
    let writer = seed(&root, "late");
    assert!(child::create(&root, b"late".to_vec(), None).await.is_err());
    writer
        .lock()
        .unwrap()
        .write(FactKind::ChildContract, b"untrusted".to_vec())
        .unwrap();
    assert!(child::contract(&root).await.is_err());
    assert!(SessionTranscriptReader::open(&root).is_err());
}

#[tokio::test]
async fn reference_fork_reopens_after_parent_rewind_and_deletion_with_a_dense_local_root() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("sessions-v2");
    let parent = root.join("one/source");
    let child = root.join("two/child");
    let grandchild = root.join("three/grandchild");
    let writer = seed(&parent, "source");
    let marker = "parent-content-only".repeat(2_000);
    let original = [
        ConversationItem::system("parent prompt"),
        ConversationItem::user(&marker),
        ConversationItem::assistant("accepted parent result"),
    ];
    for row in &original {
        writer
            .lock()
            .unwrap()
            .append(std::slice::from_ref(row), false)
            .unwrap();
    }
    let (fork, rows) = child::pin(&parent, "source", None).await.unwrap();
    assert_eq!(
        to_jsonl_bytes(&rows).unwrap(),
        to_jsonl_bytes(&original).unwrap()
    );
    assert_eq!(fork.head, 1);
    assert_eq!(child::pin(&parent, "source", None).await.unwrap().0, fork);
    let mut forged = fork.clone();
    forged.head = 0;
    assert!(child::create(&child, vec![1], Some(forged)).await.is_err());
    let mut forged = fork.clone();
    forged.cut.accepted_tail_crc32c ^= 1;
    assert!(child::create(&child, vec![1], Some(forged)).await.is_err());
    let mut forged = fork.clone();
    forged.boundary += 1;
    assert!(child::create(&child, vec![1], Some(forged)).await.is_err());
    {
        let mut owner = writer.lock().unwrap();
        owner.replace(&[], None, Some(0)).unwrap();
        owner
            .append(&[ConversationItem::user("later parent branch")], false)
            .unwrap();
    }
    drop(writer);
    JsonlStorageAdapter::with_explicit_session_dir(parent.clone())
        .delete_session(&info("source"))
        .await
        .unwrap();
    assert!(!parent.exists());

    let contract = b"original".to_vec();
    let cut = child::create(&child, contract.clone(), Some(fork.clone()))
        .await
        .unwrap();
    // Simulate losing the writer between admission and metadata publication.
    assert!(SessionTranscriptReader::open(&child).is_err());
    assert!(SessionTranscriptReader::published_summary(&child).is_err());
    assert_eq!(
        child::contract(&child).await.unwrap(),
        (contract.clone(), cut)
    );
    assert_eq!(
        child::create(&child, contract.clone(), Some(fork))
            .await
            .unwrap(),
        cut
    );
    child::init_fork(&child, summary("child"), None)
        .await
        .unwrap();
    let owner = Journal::acquire(&child).unwrap();
    let mut expected = rows;
    expected[0] = ConversationItem::system("fresh prompt");
    expected.insert(1, ConversationItem::user("child project"));
    expected.push(ConversationItem::user("assignment"));
    {
        let mut local = owner.lock().unwrap();
        local.replace(&expected, None, None).unwrap();
        let reply = ConversationItem::assistant("child result");
        local.append(std::slice::from_ref(&reply), false).unwrap();
        expected.push(reply);
    }
    drop(owner);
    let disk = recovery::scan(&child).unwrap();
    let journal = chain::fold(&disk.frames).unwrap();
    assert_eq!(journal.parents, [0, 0]);
    assert_eq!(journal.head, 1);
    assert!(
        journal
            .frames
            .iter()
            .all(|frame| frame.operation().is_none_or(|op| {
                let Operation::V1 { facts, .. } = op;
                facts.iter().all(|fact| {
                    let bytes = cas::resolve(&child, &fact.payload).unwrap();
                    !String::from_utf8_lossy(&bytes).contains("parent-content-only")
                        && !String::from_utf8_lossy(&bytes).contains("accepted parent result")
                })
            }))
    );
    assert!(fs::read_dir(child.join("blobs")).unwrap().next().is_none());
    let reader = SessionTranscriptReader::open(&child).unwrap();
    assert_eq!(
        reader.bytes(CHAT_HISTORY_FILE).unwrap(),
        to_jsonl_bytes(&expected).unwrap()
    );
    assert!(reader.updates().unwrap().is_empty());
    assert_eq!(child::contract(&child).await.unwrap(), (contract, cut));

    let (lineage, _) = child::pin(&child, "child", None).await.unwrap();
    child::create(&grandchild, vec![1], Some(lineage))
        .await
        .unwrap();
    child::init_fork(&grandchild, summary("grandchild"), None)
        .await
        .unwrap();
    let owner = Journal::acquire(&child).unwrap();
    owner
        .lock()
        .unwrap()
        .replace(&expected[..3], None, Some(0))
        .unwrap();
    drop(owner);
    let owner = Journal::acquire(&child).unwrap();
    assert_eq!(
        to_jsonl_bytes(&owner.lock().unwrap().chat().unwrap()).unwrap(),
        to_jsonl_bytes(&expected[..3]).unwrap()
    );
    drop(owner);
    fs::remove_dir_all(child).unwrap();
    let reader = SessionTranscriptReader::open(&grandchild).unwrap();
    assert_eq!(
        reader.bytes(CHAT_HISTORY_FILE).unwrap(),
        to_jsonl_bytes(&expected).unwrap()
    );
    fs::remove_dir_all(home.path().join("session-pins-v2")).unwrap();
    assert!(SessionTranscriptReader::open(&grandchild).is_err());
    assert!(child::contract(&grandchild).await.is_err());
}

#[tokio::test]
async fn pin_ignores_a_later_broken_lease_but_rejects_missing_source_blobs() {
    let home = tempfile::tempdir().unwrap();
    let parent = home.path().join("source");
    let dir = home.path().join("child");
    let writer = seed(&parent, "source");
    let rows = [
        ConversationItem::user("a".repeat(INLINE_LIMIT + 1)),
        ConversationItem::assistant("done"),
    ];
    writer.lock().unwrap().append(&rows, false).unwrap();
    let (first, _) = child::pin(&parent, "source", None).await.unwrap();
    drop(writer);
    let (later, _) = child::pin(&parent, "source", None).await.unwrap();
    assert!(later.cut.prev_gen > first.cut.prev_gen);
    let pinned = fs::read_dir(home.path().join("session-pins-v2"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::remove_dir_all(&parent).unwrap();
    let lease = format!("lease.{:06}.json", later.cut.prev_gen);
    fs::write(pinned.join("lease").join(lease), b"broken").unwrap();
    assert!(later.input(&dir).await.is_err());
    child::create(&dir, vec![1], Some(first)).await.unwrap();
    child::init_fork(&dir, summary("child"), None)
        .await
        .unwrap();
    assert_eq!(
        SessionTranscriptReader::open(&dir)
            .unwrap()
            .bytes(CHAT_HISTORY_FILE)
            .unwrap(),
        to_jsonl_bytes(&rows).unwrap()
    );
    fs::remove_dir_all(pinned.join("blobs")).unwrap();
    assert!(child::contract(&dir).await.is_err());
    assert!(SessionTranscriptReader::open(&dir).is_err());
}

#[tokio::test]
async fn fork_of_legacy_source_promotes_once_and_never_inherits_updates() {
    let home = tempfile::tempdir().unwrap();
    let source = info("legacy");
    let old = xai_grok_config::legacy_sessions_cwd_dir_in(home.path(), &source.cwd).join("legacy");
    let cwd = xai_grok_config::sessions_cwd_dir_in(home.path(), &source.cwd);
    fs::create_dir_all(&old).unwrap();
    let rows = [
        ConversationItem::system("sys"),
        ConversationItem::user("prior"),
        ConversationItem::assistant("done"),
    ];
    let original = to_jsonl_bytes(&rows).unwrap();
    fs::write(
        old.join(SUMMARY_FILE),
        serde_json::to_vec(&summary("legacy")).unwrap(),
    )
    .unwrap();
    fs::write(old.join(CHAT_HISTORY_FILE), &original).unwrap();
    let dir = cwd.join("legacy");
    assert!(child::create(&dir, vec![1], None).await.is_err());
    assert!(!dir.exists());
    let (mut fork, _) = child::pin(&dir, "legacy", None).await.unwrap();
    assert!(
        SessionTranscriptReader::open(&dir)
            .unwrap()
            .accepted_cut()
            .is_some()
    );
    assert_eq!(fs::read(old.join(CHAT_HISTORY_FILE)).unwrap(), original);
    fork.projection = child::Projection::Normalized;
    let root = cwd.join("child");
    child::create(&root, vec![1], Some(fork)).await.unwrap();
    child::init_fork(&root, summary("child"), None)
        .await
        .unwrap();
    let reader = SessionTranscriptReader::open(&root).unwrap();
    assert!(reader.updates().unwrap().is_empty());
    let rows = reader.chat_history().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[1].text_content().contains("<background_context>"));
    assert!(rows[1].text_content().contains("prior"));
}

#[cfg(unix)]
#[tokio::test]
async fn pin_never_authorizes_an_extra_link_to_the_writer() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("source");
    let writer = seed(&dir, "source");
    child::pin(&dir, "source", None).await.unwrap();
    let mut owner = writer.lock().unwrap();
    let view = owner.snapshot().unwrap();
    let alias = home.path().join("extra");
    fs::hard_link(view.active_segment().unwrap(), &alias).unwrap();
    assert!(
        owner
            .append(&[ConversationItem::user("blocked")], false)
            .is_err()
    );
    fs::remove_file(alias).unwrap();
    owner
        .append(&[ConversationItem::user("accepted")], false)
        .unwrap();
}
