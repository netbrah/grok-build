//! Legacy import is a pure read. This module cannot acquire a legacy lock,
//! repair a mirror, publish a cache or retire an authority.
use super::super::{CHAT_HISTORY_FILE, SUMMARY_FILE, UPDATES_FILE};
use super::{Files, invalid, optional};
use crate::session::storage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
};
use xai_grok_config::session_io as fs;

const LIMIT: u64 = 256 * 1024 * 1024;
pub(super) const SIDECARS: &[&str] = &[
    "plan.json",
    "plan.md",
    "plan_mode.json",
    "signals.json",
    "goal/state.json",
    "goal_mode.json",
    "tool_state.json",
    "title_refresh_idx",
    "system_prompt.txt",
    "prompt_context.json",
    "feedback.jsonl",
];

pub(super) fn source(dir: &Path) -> Option<PathBuf> {
    let cwd = dir.parent()?;
    let root = cwd.parent()?;
    if root.ends_with("sessions-v2") {
        return Some(
            root.with_file_name("sessions")
                .join(cwd.file_name()?)
                .join(dir.file_name()?),
        );
    }
    Some(dir.to_owned())
}

pub(super) fn read_sidecar(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let file = fs::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata()?.nlink() != 1 {
            return Err(invalid("hardlinked session sidecar"));
        }
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid("oversized sidecar"));
    }
    Ok(bytes)
}

fn tree(dir: &Path, relative: &str, files: &mut Files, depth: usize) -> io::Result<()> {
    if depth > 32 {
        return Err(invalid("sidecar nesting limit"));
    }
    for path in optional(fs::list(&dir.join(relative)))?.unwrap_or_default() {
        let name = path
            .strip_prefix(dir)
            .map_err(invalid)?
            .to_str()
            .ok_or_else(|| invalid("invalid sidecar name"))?;
        if std::fs::symlink_metadata(&path)?.is_dir() {
            tree(dir, name, files, depth + 1)?;
        } else {
            files.insert(name.to_owned(), read_sidecar(&path)?);
        }
    }
    Ok(())
}

pub(super) fn sidecars(dir: &Path, files: &mut Files) -> io::Result<()> {
    for &name in SIDECARS {
        if name == "tool_state.json"
            && std::fs::symlink_metadata(dir.join(name)).is_ok_and(|m| m.is_dir())
        {
            continue;
        }
        if let Some(bytes) = optional(read_sidecar(&dir.join(name)))? {
            files.insert(name.to_owned(), bytes);
        }
    }
    if let Some(old) = files.remove("goal_mode.json")
        && let Some(new) = files.insert("goal/state.json".into(), old.clone())
        && new != old
    {
        return Err(invalid("conflicting legacy goal snapshots"));
    }
    tree(dir, "compaction", files, 0)?;
    tree(dir, "workflows", files, 0)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn blob(dir: &Path, reference: &Value, kind: &str) -> io::Result<Vec<u8>> {
    let hash = reference
        .get("digest")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("missing blob digest"))?;
    if hash.len() != 64
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        || reference.get("kind").and_then(Value::as_str) != Some(kind)
    {
        return Err(invalid("bad legacy reference"));
    }
    let path = if kind == "ordinary_history_jsonl" {
        dir.join("history").join(format!("{hash}.jsonl"))
    } else {
        dir.join("blobs").join(format!("{hash}.json"))
    };
    let bytes = fs::read(&path, LIMIT).map_err(invalid)?;
    if digest(&bytes) != hash
        || reference.get("byte_len").and_then(Value::as_u64) != Some(bytes.len() as u64)
    {
        return Err(invalid("bad legacy digest or length"));
    }
    Ok(bytes)
}

// Field order here is the order of the legacy transaction digest. A map
// round trip can reorder keys and would reject a valid old transaction.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Boundary {
    items: u64,
    digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Before {
    boundary: Boundary,
    byte_len: u64,
    raw_digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    kind: String,
    byte_len: u64,
    digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    format_version: u32,
    blob: Reference,
    boundary: Boundary,
}

#[derive(Serialize)]
struct Transaction<'a> {
    lineage: &'a str,
    previous_generation: u64,
    previous_checkpoint_digest: Option<&'a str>,
    previous_authority_digest: Option<&'a str>,
    before: Before,
    after_image: Image,
    checkpoint_digest: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection_digest: Option<&'a str>,
}

fn hash_at<'a>(head: &'a Value, pointer: &str) -> io::Result<&'a str> {
    head.pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
        .ok_or_else(|| invalid("missing legacy digest"))
}

// The before/after boundary hashed a compact JSON array. Reconstruct the
// array from the original lines before dropping provider-only fields.
fn boundary(bytes: &[u8]) -> io::Result<Boundary> {
    let mut hasher = Sha256::new();
    hasher.update(b"[");
    let mut items = 0;
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let value = line
            .strip_suffix(b"\n")
            .ok_or_else(|| invalid("incomplete committed history"))?;
        serde_json::from_slice::<serde::de::IgnoredAny>(value).map_err(invalid)?;
        if items > 0 {
            hasher.update(b",");
        }
        hasher.update(value);
        items += 1;
    }
    hasher.update(b"]");
    Ok(Boundary {
        items,
        digest: format!("{:x}", hasher.finalize()),
    })
}

fn authoritative_chat(dir: &Path, files: &mut Files) -> io::Result<()> {
    let native = dir.join("native_history");
    let Some(bytes) = optional(fs::read(&native.join("authority.json"), 1024 * 1024))? else {
        for name in [
            "authority.required",
            "current.json",
            "backup.json",
            "materialized.json",
        ] {
            if optional(fs::open(&native.join(name)))?.is_some() {
                return Err(invalid("missing legacy head"));
            }
        }
        return Ok(());
    };
    let head: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    let field = |key: &str| {
        head.get(key)
            .ok_or_else(|| invalid("missing legacy head field"))
    };
    let lineage = field("lineage")?
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("missing legacy lineage"))?;
    let transaction = field("transaction")?
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("missing legacy transaction"))?;
    if !matches!(field("schema_version")?.as_u64(), Some(1..=3))
        || !matches!(field("high_water")?.as_u64(), Some(1..))
    {
        return Err(invalid("invalid legacy generation"));
    }
    let checkpoint: Value =
        serde_json::from_slice(&blob(&native, field("checkpoint")?, "checkpoint")?)
            .map_err(invalid)?;
    if checkpoint.pointer("/lineage/id") != Some(field("lineage")?)
        || checkpoint.get("generation") != Some(field("high_water")?)
        || checkpoint.get("high_water") != head.get("high_water")
    {
        return Err(invalid("contradictory legacy checkpoint"));
    }
    if head.get("record_kind").is_none() {
        return Ok(());
    }
    if field("record_kind")? != "native_compound_commit"
        || field("schema_version")? != 3
        || field("policy_revision")? != 1
        || field("reader_floor")? != 3
        || field("limits_revision")? != 2
        || field("previous_generation")?
            .as_u64()
            .and_then(|n| n.checked_add(1))
            != field("high_water")?.as_u64()
        || fs::read(
            &native
                .join("blobs")
                .join(format!("{}.json", digest(&bytes))),
            LIMIT,
        )
        .map_err(invalid)?
            != bytes
    {
        return Err(invalid("contradictory compound commit"));
    }
    let generation = field("previous_generation")?
        .as_u64()
        .ok_or_else(|| invalid("missing generation"))?;
    if (generation == 0) != field("previous_checkpoint")?.is_null()
        || (generation == 0) != field("previous_authority_digest")?.is_null()
        || checkpoint
            .get("previous_checkpoint")
            .is_some_and(|v| Some(v) != head.get("previous_checkpoint"))
    {
        return Err(invalid("contradictory legacy predecessor"));
    }
    let has_previous = generation > 0;
    let previous_checkpoint_digest = has_previous
        .then(|| hash_at(&head, "/previous_checkpoint/digest"))
        .transpose()?;
    let previous_authority_digest = has_previous
        .then(|| hash_at(&head, "/previous_authority_digest"))
        .transpose()?;
    let has_projection = !field("projection")?.is_null();
    let prefix = match field("operation")?.as_str() {
        Some("projection") if has_projection => {
            blob(&native, field("projection")?, "projection_metadata")?;
            "s3p"
        }
        Some("rewrite") if !has_projection => "s3r",
        Some("native_checkpoint") if !has_projection && field("after_image")?.is_null() => {
            return Ok(());
        }
        _ => return Err(invalid("unknown legacy operation")),
    };
    let key = Transaction {
        lineage,
        previous_generation: generation,
        previous_checkpoint_digest,
        previous_authority_digest,
        before: serde_json::from_value(field("before")?.clone()).map_err(invalid)?,
        after_image: serde_json::from_value(field("after_image")?.clone()).map_err(invalid)?,
        checkpoint_digest: hash_at(&head, "/checkpoint/digest")?,
        projection_digest: has_projection
            .then(|| hash_at(&head, "/projection/digest"))
            .transpose()?,
    };
    hash_at(&head, "/before/raw_digest")?;
    hash_at(&head, "/before/boundary/digest")?;
    if key.after_image.format_version != 1
        || transaction != format!("{prefix}:{}", digest(&serde_json::to_vec(&key)?))
    {
        return Err(invalid("invalid legacy transaction"));
    }
    let image = blob(
        &native,
        head.pointer("/after_image/blob")
            .ok_or_else(|| invalid("missing committed chat"))?,
        "ordinary_history_jsonl",
    )?;
    let actual = boundary(&image)?;
    if actual.digest != key.after_image.boundary.digest
        || actual.items != key.after_image.boundary.items
    {
        return Err(invalid("contradictory legacy after image"));
    }
    let mirror = files
        .get(CHAT_HISTORY_FILE)
        .map(Vec::as_slice)
        .unwrap_or_default();
    // A truncating rewrite can leave the old mirror starting with the
    // new history. Prefer the committed image in that case as well.
    let lagging =
        key.before.byte_len == mirror.len() as u64 && key.before.raw_digest == digest(mirror);
    if lagging || !mirror.starts_with(&image) {
        if !mirror.is_empty() && !lagging && !image.starts_with(mirror) {
            return Err(invalid("divergent legacy chat"));
        }
        files.insert(CHAT_HISTORY_FILE.into(), image);
    }
    Ok(())
}

fn derive_identity(summary: &mut storage::Summary) {
    if summary.worktree_label.is_none()
        && let Some(identity) =
            crate::session::worktree::worktree_identity_for_cwd(&summary.info.cwd)
    {
        if summary.session_kind.is_none() {
            summary.stamp_worktree_identity(&identity);
        } else {
            summary.worktree_label = Some(identity.label);
        }
    }
}

pub(super) fn summary(dir: &Path) -> io::Result<storage::Summary> {
    let mut value = serde_json::from_slice(&fs::read(&dir.join(SUMMARY_FILE), 16 * 1024 * 1024)?)
        .map_err(invalid)?;
    derive_identity(&mut value);
    Ok(value)
}

pub(super) fn normalize(files: &mut Files) -> io::Result<()> {
    let mut summary: storage::Summary =
        serde_json::from_slice(files.get(SUMMARY_FILE).ok_or(io::ErrorKind::NotFound)?)
            .map_err(invalid)?;
    if let Some(bytes) = files.get_mut(UPDATES_FILE) {
        let lines = storage::filter_rewind_lines(
            std::str::from_utf8(bytes)
                .map_err(invalid)?
                .lines()
                .collect(),
        );
        let mut selected = lines.join("\n").into_bytes();
        if !selected.is_empty() {
            selected.push(b'\n');
        }
        *bytes = selected;
    }
    let chat = if let Some(bytes) = files.get(CHAT_HISTORY_FILE) {
        storage::jsonl::legacy_items(bytes, summary.chat_format_version)?
    } else {
        storage::chat_rebuild::from_bytes(
            files
                .get(UPDATES_FILE)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        )?
    };
    derive_identity(&mut summary);
    if files.contains_key(CHAT_HISTORY_FILE) || files.contains_key(UPDATES_FILE) {
        summary.num_chat_messages = chat.len();
    }
    summary.num_messages = files.get(UPDATES_FILE).map_or(summary.num_messages, |b| {
        b.split(|&ch| ch == b'\n')
            .filter(|l| !l.trim_ascii().is_empty())
            .count()
    });
    files.insert(CHAT_HISTORY_FILE.into(), storage::to_jsonl_bytes(&chat)?);
    files.insert(SUMMARY_FILE.into(), serde_json::to_vec_pretty(&summary)?);
    Ok(())
}

// Check object identity as well as the normalized projection. A rewrite
// with identical contents still invalidates the source we pinned for CoW.
#[derive(PartialEq)]
pub(super) struct Inventory(Vec<(PathBuf, u64, u64, std::time::SystemTime, u64)>);

pub(super) fn inventory(dir: &Path) -> io::Result<Inventory> {
    let mut paths = fs::list(dir)?;
    for name in [
        "native_history",
        "goal",
        "workflows",
        "compaction",
        "compaction_checkpoints",
    ] {
        let root = dir.join(name);
        let mut todo = vec![(root, 0)];
        while let Some((root, depth)) = todo.pop() {
            if depth > 32 || paths.len() > 100_000 {
                return Err(invalid("legacy directory inventory exceeds limit"));
            }
            for file in optional(fs::list(&root))?.unwrap_or_default() {
                if name != "native_history" && std::fs::symlink_metadata(&file)?.is_dir() {
                    todo.push((file.clone(), depth + 1));
                }
                paths.push(file);
            }
        }
    }
    paths.push(dir.to_owned());
    let mut result = Vec::with_capacity(paths.len());
    for path in paths {
        let metadata = std::fs::symlink_metadata(&path)?;
        #[cfg(unix)]
        let (device, inode) = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(not(unix))]
        let (device, inode) = (0, 0);
        result.push((path, device, inode, metadata.modified()?, metadata.len()));
    }
    Ok(Inventory(result))
}

pub(super) fn read(dir: &Path) -> io::Result<Files> {
    stable_read(dir).map(|(files, _)| files)
}

pub(super) fn stable_read(dir: &Path) -> io::Result<(Files, Inventory)> {
    // The summary is the v1 publication marker. A lookup of an absent
    // session must never need to create its directory.
    fs::open(&dir.join(SUMMARY_FILE))?;
    let before = inventory(dir).map_err(invalid)?;
    let files = read_files(dir).map_err(invalid)?;
    if inventory(dir).map_err(invalid)? != before {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "legacy session changed during read",
        ));
    }
    Ok((files, before))
}

fn read_files(dir: &Path) -> io::Result<Files> {
    let mut files = Files::new();
    files.insert(
        SUMMARY_FILE.into(),
        fs::read(&dir.join(SUMMARY_FILE), 16 * 1024 * 1024)?,
    );
    for name in [
        CHAT_HISTORY_FILE,
        UPDATES_FILE,
        "usage.json",
        "events.jsonl",
        "rewind_points.jsonl",
        "btw_history.jsonl",
        "announcement_state.json",
    ] {
        if let Some(bytes) = optional(read_sidecar(&dir.join(name)))? {
            files.insert(name.to_owned(), bytes);
        }
    }
    authoritative_chat(dir, &mut files)?;
    sidecars(dir, &mut files)?;
    tree(dir, "compaction_checkpoints", &mut files, 0)?;
    normalize(&mut files)?;
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sampling::ConversationItem;
    use crate::session::{
        SessionTranscriptReader,
        info::Info,
        persistence::{Summary, default_model_id},
        storage::{JsonlStorageAdapter, StorageAdapter, to_jsonl_bytes},
    };
    use agent_client_protocol::SessionId;
    use std::fs as disk;

    fn fixture(home: &Path) -> (Info, PathBuf, PathBuf) {
        let info = Info {
            id: SessionId::new("legacy-user"),
            cwd: "/workspace".into(),
        };
        let old = xai_grok_config::legacy_sessions_cwd_dir_in(home, &info.cwd).join("legacy-user");
        let new = xai_grok_config::sessions_cwd_dir_in(home, &info.cwd).join("legacy-user");
        disk::create_dir_all(old.join("workflows/run")).unwrap();
        disk::create_dir(old.join("goal")).unwrap();
        let summary = Summary::new(&info, default_model_id()).unwrap();
        disk::write(
            old.join(SUMMARY_FILE),
            serde_json::to_vec(&summary).unwrap(),
        )
        .unwrap();
        disk::write(
            old.join(CHAT_HISTORY_FILE),
            to_jsonl_bytes(&[ConversationItem::user("original")]).unwrap(),
        )
        .unwrap();
        for name in [
            "plan.json",
            "plan_mode.json",
            "signals.json",
            "goal/state.json",
            "workflows/run/state.json",
            "workflows/run/args.json",
        ] {
            disk::write(old.join(name), b"{}").unwrap();
        }
        (info, old, new)
    }
    fn snapshot(root: &Path) -> Vec<(PathBuf, std::time::SystemTime, Vec<u8>)> {
        let mut result = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            let meta = disk::symlink_metadata(&path).unwrap();
            let bytes = if meta.is_dir() {
                pending.extend(fs::list(&path).unwrap());
                Vec::new()
            } else {
                disk::read(&path).unwrap()
            };
            result.push((path, meta.modified().unwrap(), bytes));
        }
        result
    }

    #[tokio::test]
    async fn read_only_resume_then_cow_preserves_every_legacy_byte_and_mtime() {
        let home = tempfile::tempdir().unwrap();
        let (info, old, new) = fixture(home.path());
        let before = snapshot(&home.path().join("sessions"));
        crate::session::persistence::mark_session_live(&old);
        let read = SessionTranscriptReader::open(&new).unwrap();
        assert!(read.accepted_cut().is_none());
        assert_eq!(read.chat_history().unwrap()[0].text_content(), "original");
        assert!(!new.exists());
        let storage = JsonlStorageAdapter::with_root(home.path().to_owned());
        storage.open_writer(&info).await.unwrap();
        for name in [
            "plan.json",
            "plan_mode.json",
            "signals.json",
            "goal/state.json",
            "workflows/run/state.json",
            "workflows/run/args.json",
        ] {
            assert_eq!(
                disk::read(old.join(name)).unwrap(),
                disk::read(new.join(name)).unwrap()
            );
        }
        storage
            .write_plan_state(&info, &crate::tools::todo::TodoState::default())
            .await
            .unwrap();
        storage
            .append_chat_message(&info, &ConversationItem::assistant("migrated"))
            .await
            .unwrap();
        storage.close_writer(&info).await.unwrap();
        let after = SessionTranscriptReader::open(&new).unwrap();
        assert!(!super::super::eligible_for_expiration(&new).unwrap());
        assert!(after.accepted_cut().is_some());
        assert_eq!(after.chat_history().unwrap().len(), 2);
        assert_eq!(snapshot(&home.path().join("sessions")), before);
        assert_eq!(read.chat_history().unwrap().len(), 1);
        assert!(super::super::Journal::acquire(&old).is_err());
        assert_eq!(storage.list_sessions(None).await.unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_symlink_socket_and_hardlink_refuse_publication() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let (_, old, new) = fixture(home.path());
        let name = old.join("workflows/run/unsafe");
        std::os::unix::fs::symlink(old.join("plan.json"), &name).unwrap();
        assert!(SessionTranscriptReader::open(&new).is_err());
        disk::remove_file(&name).unwrap();
        disk::hard_link(old.join("plan.json"), &name).unwrap();
        assert!(SessionTranscriptReader::open(&new).is_err());
        disk::remove_file(&name).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(&name).unwrap();
        assert!(super::super::Journal::acquire(&new).is_err());
        assert!(!new.join("summary.json").exists());
    }

    #[test]
    fn committed_truncation_wins_over_a_lagging_mirror_without_legacy_writes() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let (_, old, new) = fixture(home.path());
        let native = old.join("native_history");
        let blobs = native.join("blobs");
        disk::create_dir_all(&blobs).unwrap();
        disk::create_dir(native.join("history")).unwrap();
        let before = disk::read(old.join(CHAT_HISTORY_FILE)).unwrap();
        let after = b"";
        let previous = Before {
            boundary: boundary(&before).unwrap(),
            byte_len: before.len() as u64,
            raw_digest: digest(&before),
        };
        let image = Image {
            format_version: 1,
            blob: Reference {
                kind: "ordinary_history_jsonl".to_owned(),
                byte_len: 0,
                digest: digest(after),
            },
            boundary: boundary(after).unwrap(),
        };
        disk::write(
            native
                .join("history")
                .join(format!("{}.jsonl", digest(after))),
            after,
        )
        .unwrap();
        let checkpoint = serde_json::to_vec(&json!({"lineage": {"id": "old"}, "generation": 1, "high_water": 1, "previous_checkpoint": null})).unwrap();
        let hash = digest(&checkpoint);
        disk::write(blobs.join(format!("{hash}.json")), &checkpoint).unwrap();
        let key = Transaction {
            lineage: "old",
            previous_generation: 0,
            previous_checkpoint_digest: None,
            previous_authority_digest: None,
            before: previous,
            after_image: image,
            checkpoint_digest: &hash,
            projection_digest: None,
        };
        let transaction = format!("s3r:{}", digest(&serde_json::to_vec(&key).unwrap()));
        let mut record = json!({
            "record_kind": "native_compound_commit", "schema_version": 3,
            "policy_revision": 1, "reader_floor": 3, "limits_revision": 2,
            "lineage": "old", "high_water": 1, "operation": "rewrite",
            "checkpoint": {"kind": "checkpoint", "byte_len": checkpoint.len(), "digest": hash},
            "transaction": transaction, "previous_generation": 0,
            "previous_checkpoint": null, "previous_authority_digest": null,
            "before": key.before, "after_image": key.after_image, "projection": null,
        });
        let write_head = |head: &Value| {
            let bytes = serde_json::to_vec(head).unwrap();
            disk::write(blobs.join(format!("{}.json", digest(&bytes))), &bytes).unwrap();
            disk::write(native.join("authority.json"), &bytes).unwrap();
        };
        write_head(&record);
        let saved = snapshot(&old);
        let reader = SessionTranscriptReader::open(&new).unwrap();
        assert!(reader.chat_history().unwrap().is_empty());
        assert_eq!(snapshot(&old), saved);
        record["transaction"] = json!("s3r:wrong");
        write_head(&record);
        assert!(SessionTranscriptReader::open(&new).is_err());
        assert!(!new.exists());
    }

    #[test]
    fn contradictory_legacy_controls_do_not_trigger_repair() {
        let home = tempfile::tempdir().unwrap();
        let (_, old, new) = fixture(home.path());
        let controls = old.join("native_history");
        disk::create_dir(&controls).unwrap();
        disk::write(controls.join("authority.required"), []).unwrap();
        let before = snapshot(&old);
        assert!(SessionTranscriptReader::open(&new).is_err());
        assert!(super::super::Journal::acquire(&new).is_err());
        assert_eq!(snapshot(&old), before);
    }

    #[tokio::test]
    async fn feedback_jsonl_preserved_in_cow_and_trace_files() {
        let home = tempfile::tempdir().unwrap();
        let (info, old, new) = fixture(home.path());
        let feedback = b"{\"rating\":\"up\",\"note\":\"great\"}\n";
        disk::write(old.join("feedback.jsonl"), feedback).unwrap();

        // Read-only reader surfaces feedback.jsonl in trace_files() and bytes().
        let reader = SessionTranscriptReader::open(&new).unwrap();
        assert!(reader.trace_files().any(|(name, _)| name == "feedback.jsonl"));
        assert_eq!(reader.bytes("feedback.jsonl"), Some(feedback.as_slice()));

        // CoW import preserves feedback.jsonl into sessions-v2/.
        let storage = JsonlStorageAdapter::with_root(home.path().to_owned());
        storage.open_writer(&info).await.unwrap();
        assert_eq!(disk::read(new.join("feedback.jsonl")).unwrap(), feedback);
        storage.close_writer(&info).await.unwrap();

        let after = SessionTranscriptReader::open(&new).unwrap();
        assert!(after.trace_files().any(|(name, _)| name == "feedback.jsonl"));
        assert_eq!(after.bytes("feedback.jsonl"), Some(feedback.as_slice()));
    }
}
