use super::*;

fn tar_names(bytes: &[u8]) -> Vec<String> {
    use flate2::read::GzDecoder;
    let mut archive = tar::Archive::new(GzDecoder::new(bytes));
    archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect()
}

// Test disk aliases at the boundary where files become owned bytes. The
// production caller uses the same artifact exclusions before opening sidecars.
fn pack_fixture(
    dir: &std::path::Path,
    caps: &ArchiveCaps,
) -> std::result::Result<Vec<u8>, ArchiveError> {
    use std::io::Read as _;
    let artifacts = crate::FeedbackDraftArtifactSet::for_session(dir);
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(dir).min_depth(1) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(mut file) = artifacts.open_non_artifact(entry.path())? else {
            continue;
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let name = entry
            .path()
            .strip_prefix(dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        files.push((name, bytes));
    }
    build_session_archive_with_caps(
        files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice())),
        "sid",
        caps,
    )
}

#[test]
fn packed_paths_reject_parent_and_draft_components_before_accounting() {
    let name = format!("{}/1.png", crate::FEEDBACK_DRAFT_IMAGES_DIRNAME);
    let entries = [
        "../escape",
        "/root",
        "bad\\path",
        name.as_str(),
        "compaction_checkpoints/ref.json",
    ];
    let bytes = build_session_archive_with_caps(
        entries.map(|path| (path, b"ok".as_slice())),
        "sid",
        &ArchiveCaps {
            archive_bytes: 2,
            file_bytes: 2,
        },
    )
    .unwrap();
    assert_eq!(tar_names(&bytes), ["sid/compaction_checkpoints/ref.json"]);
    assert!(matches!(
        build_session_archive([("summary.json", b"{}".as_slice())], "../"),
        Err(ArchiveError::Empty)
    ));
}

#[test]
fn session_archive_skips_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("chat_history.jsonl"), b"ok").unwrap();
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, b"do-not-upload").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, dir.path().join("leak")).unwrap();

    let bytes = pack_fixture(dir.path(), &FEEDBACK_ARCHIVE_CAPS).unwrap();
    let names = tar_names(&bytes);
    assert!(
        names.iter().any(|n| n.ends_with("chat_history.jsonl")),
        "{names:?}"
    );
    assert!(
        names.iter().all(|n| !n.ends_with("leak")),
        "symlink must not be packed: {names:?}"
    );
}

#[test]
fn session_archive_skips_feedback_draft_artifacts_before_accounting() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("trace.jsonl"), b"ok").unwrap();
    let artifacts = [
        crate::FEEDBACK_DRAFTS_FILENAME,
        crate::FEEDBACK_DRAFTS_LOCK_FILENAME,
        ".feedback_drafts.tmp-live",
    ];
    for name in artifacts {
        std::fs::write(dir.path().join(name), b"x").unwrap();
    }

    let caps = ArchiveCaps {
        archive_bytes: 64,
        file_bytes: 2,
    };
    let names = tar_names(
        &pack_fixture(dir.path(), &caps)
            .expect("excluded drafts must not consume the archive budget"),
    );
    assert!(names.contains(&"sid/trace.jsonl".to_owned()));
    for name in artifacts {
        assert!(!names.contains(&format!("sid/{name}")), "{names:?}");
    }
}

#[test]
fn session_archive_skips_feedback_draft_images_dir() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("trace.jsonl"), b"ok").unwrap();
    let draft_id = crate::FeedbackDraftId::from("01931111-aaaa-7bbb-8ccc-ddddeeeeffff".to_owned());
    let images = crate::feedback_draft_images_dir(dir.path(), &draft_id);
    std::fs::create_dir_all(&images).unwrap();
    std::fs::write(images.join("0.png"), b"\x89PNG screenshot bytes").unwrap();
    std::fs::write(
        images.join("metadata.json"),
        br#"[{"fileName":"0.png","mimeType":"image/png","byteLen":21}]"#,
    )
    .unwrap();

    let names = tar_names(&pack_fixture(dir.path(), &FEEDBACK_ARCHIVE_CAPS).unwrap());

    assert_eq!(names, vec!["sid/trace.jsonl"]);
}

#[cfg(unix)]
#[test]
fn session_archive_skips_feedback_draft_hardlink_under_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let draft = dir.path().join(crate::FEEDBACK_DRAFTS_FILENAME);
    std::fs::write(&draft, b"private draft").unwrap();
    std::fs::hard_link(&draft, dir.path().join("innocent.json")).unwrap();
    std::fs::write(dir.path().join("trace.jsonl"), b"ok").unwrap();

    let names = tar_names(&pack_fixture(dir.path(), &FEEDBACK_ARCHIVE_CAPS).unwrap());

    assert_eq!(names, vec!["sid/trace.jsonl"]);
}

/// Hitting the total cap truncates the archive instead of failing it: a session just over the cap still uploads what was packed.
#[test]
fn archive_truncates_at_total_cap_instead_of_failing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.jsonl"), vec![b'x'; 8]).unwrap();
    std::fs::write(dir.path().join("b.jsonl"), vec![b'y'; 8]).unwrap();
    std::fs::write(dir.path().join("c.jsonl"), vec![b'z'; 8]).unwrap();

    let caps = ArchiveCaps {
        archive_bytes: 10,
        file_bytes: 10,
    };
    let bytes = pack_fixture(dir.path(), &caps).expect("capped archive must still build");
    let names = tar_names(&bytes);
    assert!(
        !names.is_empty() && names.len() < 3,
        "expected a truncated (but non-empty) archive: {names:?}"
    );
}

/// An archive where every file was skipped must fail, not upload an empty gzip while reporting success.
#[test]
fn archive_with_nothing_packed_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("huge.jsonl"), vec![b'x'; 32]).unwrap();

    let caps = ArchiveCaps {
        archive_bytes: 64,
        file_bytes: 8,
    };
    let err = pack_fixture(dir.path(), &caps)
        .expect_err("all-skipped session must not produce an archive");
    assert!(err.to_string().contains("empty"), "{err}");
}
