use super::*;
use crate::session::SessionTranscriptReader;
use crate::session::storage::{journal_v2, search_content::test_summary};
use std::fs;
use tempfile::TempDir;

fn published(dir: &TempDir, text: &str) -> SessionTranscriptReader {
    let info = test_summary("sid", "/tmp", "example");
    let item = crate::sampling::ConversationItem::user(text);
    let mut chat = serde_json::to_vec(&item).unwrap();
    chat.push(b'\n');
    journal_v2::import(
        dir.path(),
        vec![
            ("summary.json".into(), serde_json::to_vec(&info).unwrap()),
            ("chat_history.jsonl".into(), chat),
        ],
    )
    .unwrap();
    SessionTranscriptReader::open(dir.path()).unwrap()
}

fn snapshot(dir: &TempDir) -> Vec<CopiedSessionFile> {
    let reader = published(dir, "hello");
    collect_session_files(dir.path(), &reader)
}

fn assert_only_transcript(files: &[CopiedSessionFile]) {
    let mut names: Vec<_> = files.iter().map(|file| file.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["chat_history.jsonl", "summary.json"]);
}

#[test]
fn collects_the_pinned_columns_after_another_commit_and_cache_damage() {
    let dir = TempDir::new().unwrap();
    let before = published(&dir, "original");
    let mut summary = before.summary().unwrap();
    summary.session_summary = "changed".into();
    let adapter = crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(
        dir.path().to_owned(),
    );
    adapter.write_summary_sync(&summary.info, &summary).unwrap();
    assert!(!before.is_current().unwrap());
    fs::write(dir.path().join("summary.json"), b"stale").unwrap();
    fs::write(dir.path().join("chat_history.jsonl"), b"unpublished").unwrap();
    let files = collect_session_files(dir.path(), &before);
    assert_only_transcript(&files);
    for file in files {
        assert_eq!(Some(file.data.as_slice()), before.bytes(&file.name));
    }
}

#[test]
fn trims_terminal_logs_but_keeps_expanded_chat_content() {
    let dir = TempDir::new().unwrap();
    let cap = archive_logs::MAX_ARCHIVED_LOG_BYTES as usize;
    let text = "z".repeat(cap + 1);
    let reader = published(&dir, &text);
    fs::create_dir(dir.path().join("terminal")).unwrap();
    fs::create_dir(dir.path().join("images")).unwrap();
    fs::write(dir.path().join("images/unreferenced.png"), b"ignored").unwrap();
    let big_log = [vec![b'h'; cap], vec![b't'; cap]].concat();
    fs::write(dir.path().join("terminal/big.log"), &big_log).unwrap();
    fs::write(dir.path().join("terminal/small.log"), b"ok").unwrap();

    let files = collect_session_files(dir.path(), &reader);
    let find = |name: &str| {
        files
            .iter()
            .find(|f| f.name == name)
            .unwrap()
            .data
            .as_slice()
    };
    let trimmed = find("terminal/big.log");
    assert_eq!(trimmed.len(), cap + archive_logs::TRIM_MARKER.len());
    assert!(trimmed.starts_with(&vec![b'h'; cap / 2]));
    assert!(trimmed.ends_with(&vec![b't'; cap / 2]));
    assert_eq!(find("terminal/small.log"), b"ok");
    assert_eq!(
        Some(find("chat_history.jsonl")),
        reader.bytes("chat_history.jsonl")
    );
    assert!(
        std::str::from_utf8(find("chat_history.jsonl"))
            .unwrap()
            .contains(&text)
    );
    assert_eq!(
        files.len(),
        4,
        "unrelated images, journal and CAS files must stay private"
    );
}

#[cfg(unix)]
#[test]
fn ignores_a_symlinked_terminal_dir() {
    let dir = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    fs::write(elsewhere.path().join("outside.log"), b"not session data").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("terminal")).unwrap();

    let files = snapshot(&dir);

    assert_only_transcript(&files);
}

#[test]
fn admits_newest_terminal_logs_until_the_copy_budget_is_spent() {
    use std::time::{Duration, SystemTime};

    let dir = TempDir::new().unwrap();
    let terminal = dir.path().join("terminal");
    fs::create_dir(&terminal).unwrap();
    let per_log = archive_logs::MAX_ARCHIVED_LOG_BYTES;
    let fits = (archive_logs::MAX_ARCHIVED_TERMINAL_BYTES / per_log) as usize;
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for i in 0..=fits {
        let log = fs::File::create(terminal.join(format!("{i:02}.log"))).unwrap();
        log.set_len(per_log).unwrap();
        log.set_modified(t0 + Duration::from_secs(i as u64))
            .unwrap();
    }

    let files = snapshot(&dir);

    let mut names: Vec<_> = files
        .iter()
        .filter(|f| f.name.starts_with("terminal/"))
        .map(|f| f.name.clone())
        .collect();
    names.sort_unstable();
    let newest: Vec<_> = (1..=fits).map(|i| format!("terminal/{i:02}.log")).collect();
    assert_eq!(names, newest, "the oldest log is the one left out");
}

#[test]
fn excludes_unreferenced_prompts_and_nested_files() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("prompts")).unwrap();
    fs::create_dir_all(dir.path().join("a/b")).unwrap();
    fs::write(dir.path().join("prompts/prompt_1.txt"), b"other timeline").unwrap();
    fs::write(dir.path().join("a/b/deep.txt"), b"deep").unwrap();
    fs::write(dir.path().join("other.txt"), b"unrelated").unwrap();
    assert_only_transcript(&snapshot(&dir));
}

#[test]
fn skips_feedback_draft_artifacts_at_every_depth() {
    let dir = TempDir::new().unwrap();
    let nested = dir.path().join("nested");
    fs::create_dir(&nested).unwrap();
    for path in [
        dir.path().join(xai_grok_feedback::FEEDBACK_DRAFTS_FILENAME),
        dir.path()
            .join(xai_grok_feedback::FEEDBACK_DRAFTS_LOCK_FILENAME),
        nested.join(format!(
            "{}123",
            xai_grok_feedback::FEEDBACK_DRAFTS_TEMP_PREFIX
        )),
        nested.join(xai_grok_feedback::FEEDBACK_DRAFTS_FILENAME),
    ] {
        fs::write(path, b"private draft").unwrap();
    }
    fs::write(nested.join("trace.jsonl"), b"trace").unwrap();

    let files = snapshot(&dir);

    assert_only_transcript(&files);
}

#[test]
fn skips_feedback_draft_images_directory() {
    let dir = TempDir::new().unwrap();
    let draft_id =
        xai_grok_feedback::FeedbackDraftId::from("01931111-aaaa-7bbb-8ccc-ddddeeeeffff".to_owned());
    let images = xai_grok_feedback::feedback_draft_images_dir(dir.path(), &draft_id);
    fs::create_dir_all(&images).unwrap();
    fs::write(images.join("0.png"), b"\x89PNG screenshot bytes").unwrap();
    fs::write(
        images.join("metadata.json"),
        br#"[{"fileName":"0.png","mimeType":"image/png","byteLen":21}]"#,
    )
    .unwrap();
    fs::write(dir.path().join("trace.jsonl"), b"trace").unwrap();

    let files = snapshot(&dir);

    assert_only_transcript(&files);
}

#[cfg(unix)]
#[test]
fn skips_feedback_draft_hardlink_under_another_name() {
    let dir = TempDir::new().unwrap();
    let draft = dir.path().join(xai_grok_feedback::FEEDBACK_DRAFTS_FILENAME);
    fs::write(&draft, b"private draft").unwrap();
    fs::hard_link(&draft, dir.path().join("innocent.json")).unwrap();
    fs::create_dir(dir.path().join("terminal")).unwrap();
    fs::hard_link(&draft, dir.path().join("terminal/innocent.log")).unwrap();
    fs::write(dir.path().join("trace.jsonl"), b"trace").unwrap();

    let files = snapshot(&dir);

    assert_only_transcript(&files);
}

#[test]
fn a_missing_or_unpublished_directory_cannot_produce_a_transcript() {
    let dir = TempDir::new().unwrap();
    for path in [dir.path().to_owned(), dir.path().join("does_not_exist")] {
        let err = SessionTranscriptReader::open(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
