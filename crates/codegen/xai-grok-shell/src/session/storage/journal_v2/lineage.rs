//! A lineage pins physical journal files once per source, outside both
//! session directories. A child owns only a checked cursor and local rows.
use super::{
    CHAT_HISTORY_FILE, ConversationItem, FactKind, Journal, SUMMARY_FILE, SessionTranscriptReader,
    Summary, child, compat_v1, decode_lines, invalid, optional, project, recovery, retry_cut,
    validate_id,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use xai_grok_config::session_io as fs;
use xai_grok_session_kernel::{
    chain,
    frame::{CasBlobRef, SegmentCutRef},
};

const POOL: &str = "session-pins-v2";
pub(super) const DIGEST: &str = "subagent-digest:v1";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Projection {
    Resume {
        target_cwd: String,
        tool_state: Option<CasBlobRef>,
    },
    Verbatim,
    Normalized,
    Digest {
        budget_chars: usize,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForkRef {
    pub source_session_id: String,
    pub cut: SegmentCutRef,
    pub head: u64,
    pub start: usize,
    pub boundary: usize,
    pub projection: Projection,
    anchor: Uuid,
    frames_hash: [u8; 32],
}

fn pinned_root(dir: &Path, anchor: Uuid) -> io::Result<PathBuf> {
    let parent = dir
        .parent()
        .ok_or_else(|| invalid("missing session parent"))?;
    let pool = if parent.ends_with(POOL) {
        parent.to_owned()
    } else if let Some(sessions) = parent.parent().filter(|p| p.ends_with("sessions-v2")) {
        sessions.with_file_name(POOL)
    } else {
        parent.join(POOL)
    };
    Ok(pool.join(anchor.to_string()))
}

fn hash(journal: &chain::Journal<'_>) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    for frame in &journal.frames {
        hash.update(frame.encode());
    }
    *hash.finalize().as_bytes()
}

fn pin_blobs(dir: &Path, pinned: &Path, journal: &chain::Journal<'_>) -> io::Result<()> {
    use xai_grok_session_kernel::frame::{JournalEntryKind as Entry, Operation, Payload};

    let mut names = BTreeSet::new();
    let mut include = |payload: &Payload| {
        if let Payload::Cas(reference) = payload {
            names.insert(format!("{}.bin", reference.blake3));
        }
    };
    for frame in &journal.frames {
        if let Some(Operation::V1 { facts, .. }) = frame.operation() {
            for fact in facts {
                include(&fact.payload);
            }
        }
        match frame.entry() {
            Entry::TurnOpened { input, .. } => include(input),
            Entry::ToolResult(result) => include(&result.output),
            Entry::TxBatch(batch) => {
                for call in &batch.calls {
                    include(&call.input);
                }
                for payload in &batch.payloads {
                    include(payload);
                }
            }
            _ => {}
        }
    }
    let destination = pinned.join("blobs");
    fs::ensure_dir(&destination)?;
    for name in names {
        fs::pin_file(&dir.join("blobs").join(&name), &destination.join(&name))?;
    }
    fs::sync_dir(&destination)
}

/// The mutable tool bridge uses atomic replacement, so capture its auxiliary
/// state by digest instead of giving two writers the same sidecar.
fn pin_tool_state(dir: &Path, pinned: &Path) -> io::Result<Option<CasBlobRef>> {
    let state = dir.join("tool_state.json");
    if std::fs::symlink_metadata(&state).is_ok_and(|m| m.is_dir()) {
        return Ok(None);
    }
    let Some(bytes) = optional(compat_v1::read_sidecar(&state))? else {
        return Ok(None);
    };
    let reference = CasBlobRef::new(&bytes);
    let path = pinned.join(format!("tools-{}.json", reference.blake3));
    match fs::publish(&path, &bytes, false) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read(&path, reference.len)? != bytes {
                return Err(invalid("fork tool state changed"));
            }
            fs::sync_dir(pinned)?;
        }
        result => result?,
    }
    Ok(Some(reference))
}

/// Hold the source mutex across the barrier, capture and directory syncs.
/// Acquiring its checked writer also promotes a legacy source through 3B.
pub(crate) async fn pin(
    dir: &Path,
    source_session_id: &str,
    resume_to: Option<&str>,
) -> io::Result<(ForkRef, Vec<ConversationItem>)> {
    validate_id(source_session_id)?;
    let dir = dir.to_owned();
    let source_session_id = source_session_id.to_owned();
    let resume_to = resume_to.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let (summary, _) = SessionTranscriptReader::published_summary(&dir)?;
        if summary.info.id.0.as_ref() != source_session_id {
            return Err(invalid("fork source identity mismatch"));
        }
        let owner = Journal::acquire(&dir)?;
        let mut writer = owner.lock().map_err(|_| invalid("journal poisoned"))?;
        writer.sync()?;
        let disk = recovery::scan(&dir)?;
        let journal = chain::fold(&disk.frames).map_err(invalid)?;
        let anchor = disk
            .leases
            .first()
            .ok_or_else(|| invalid("missing lease"))?
            .writer_uuid;
        let target = pinned_root(&dir, anchor)?;
        fs::ensure_dir(&target)?;
        pin_blobs(&dir, &target, &journal)?;
        for name in ["lease", "journal"] {
            let destination = target.join(name);
            fs::ensure_dir(&destination)?;
            for path in fs::list(&dir.join(name))? {
                let name = path
                    .file_name()
                    .ok_or_else(|| invalid("invalid pin name"))?;
                if !name.as_encoded_bytes().starts_with(b".tmp-") {
                    let alias = destination.join(name);
                    fs::pin_file(&path, &alias)?;
                    if disk.active.as_ref() == Some(&path) {
                        writer.register_pin(alias);
                    }
                }
            }
            fs::sync_dir(&destination)?;
        }
        writer.sync()?;
        let items = writer.chat()?;
        let reference = ForkRef {
            source_session_id,
            cut: journal.tail.ok_or_else(|| invalid("missing source cut"))?,
            head: journal.head,
            start: 0,
            boundary: items.len(),
            projection: match resume_to {
                Some(target_cwd) => Projection::Resume {
                    target_cwd,
                    tool_state: pin_tool_state(&dir, &target)?,
                },
                None => Projection::Verbatim,
            },
            anchor,
            frames_hash: hash(&journal),
        };
        Ok((reference, items))
    })
    .await
    .map_err(io::Error::other)?
}

impl ForkRef {
    /// Re-open the pinned input even if the parent has been rewound or deleted.
    pub(crate) async fn input(&self, dir: &Path) -> io::Result<Vec<ConversationItem>> {
        let reference = self.clone();
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || reference.selected(&dir, 0))
            .await
            .map_err(io::Error::other)?
    }

    fn source(&self, dir: &Path, depth: usize) -> io::Result<(super::Files, Summary)> {
        if dir.file_name().and_then(|s| s.to_str()) == Some(&self.source_session_id) {
            return Err(invalid("self-referencing subagent fork"));
        }
        if depth >= 64 {
            return Err(invalid("excessive or cyclic fork ancestry"));
        }
        let pinned = pinned_root(dir, self.anchor)?;
        let disk = retry_cut(|| recovery::scan_at(&pinned, Some(self.cut)))?;
        if disk.leases.first().map(|lease| lease.writer_uuid) != Some(self.anchor) {
            return Err(invalid("fork lease identity changed"));
        }
        let journal = chain::fold(&disk.frames).map_err(invalid)?;
        if journal.head != self.head || hash(&journal) != self.frames_hash {
            return Err(invalid("fork head or source history changed"));
        }
        let source = project(&pinned, &journal, depth + 1)?;
        let summary: Summary = serde_json::from_slice(
            source
                .files
                .get(SUMMARY_FILE)
                .ok_or_else(|| invalid("missing fork source"))?,
        )?;
        if summary.info.id.0.as_ref() != self.source_session_id {
            return Err(invalid("fork source identity changed"));
        }
        Ok((source.files, summary))
    }

    pub(super) fn tool_state(&self, dir: &Path) -> io::Result<Option<Vec<u8>>> {
        let Projection::Resume {
            tool_state: Some(reference),
            ..
        } = &self.projection
        else {
            return Ok(None);
        };
        if !reference.is_valid() {
            return Err(invalid("invalid tool state reference"));
        }
        let source =
            pinned_root(dir, self.anchor)?.join(format!("tools-{}.json", reference.blake3));
        let data = fs::read(&source, reference.len)?;
        if CasBlobRef::new(&data) != *reference {
            return Err(invalid("invalid pinned tool state"));
        }
        Ok(Some(data))
    }

    pub(super) fn resume_state(
        &self,
        dir: &Path,
        summary: &Summary,
    ) -> io::Result<Option<Vec<u8>>> {
        use super::super::{SIGNALS_FILE, USAGE_FILE, jsonl};
        if !matches!(self.projection, Projection::Resume { .. }) {
            return Ok(None);
        }
        if let Some(data) = self.tool_state(dir)? {
            fs::publish(&dir.join("tool_state.json"), &data, true)?;
        }
        let (mut files, _) = self.source(dir, 0)?;
        let Some(mut usage) = files.remove(USAGE_FILE) else {
            return Ok(None);
        };
        jsonl::restamp_copied_usage(&mut usage, &summary.info.id, None)?;
        if let Some(signals) = jsonl::seed_signals_turn_from_usage(&usage)? {
            fs::publish(&dir.join(SIGNALS_FILE), &signals, true)?;
        }
        Ok(Some(usage))
    }

    pub(super) fn selected(&self, dir: &Path, depth: usize) -> io::Result<Vec<ConversationItem>> {
        let (files, summary) = self.source(dir, depth)?;
        let mut items: Vec<ConversationItem> = decode_lines(
            files
                .get(CHAT_HISTORY_FILE)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        )?;
        if self.boundary > items.len() || self.start > self.boundary {
            return Err(invalid("invalid fork turn boundary"));
        }
        items.truncate(self.boundary);
        if self.start > 0 {
            let system = usize::from(matches!(items.first(), Some(ConversationItem::System(_))));
            items.drain(system..self.start);
        }
        if let Projection::Resume { target_cwd, .. } = &self.projection
            && target_cwd != &summary.info.cwd
        {
            crate::sampling::transform_conversation_cwd(&mut items, &summary.info.cwd, target_cwd);
        }
        Ok(items)
    }

    pub(super) fn render(
        &self,
        dir: &Path,
        depth: usize,
        earlier: Option<&str>,
    ) -> io::Result<Vec<u8>> {
        let mut items = self.selected(dir, depth)?;
        match self.projection {
            Projection::Resume { .. } | Projection::Verbatim => {}
            Projection::Normalized => {
                crate::sampling::fork_filter_chat(&mut items);
                items = xai_grok_subagent_resolution::context::normalize_forked_context(items).0;
            }
            Projection::Digest { budget_chars } => {
                use xai_grok_subagent_resolution::digest::{
                    plan_forked_context_digest, render_forked_context_digest,
                };
                let plan = plan_forked_context_digest(&items, budget_chars);
                let digest = render_forked_context_digest(&items, budget_chars, &plan, earlier);
                items = vec![
                    ConversationItem::system(String::new()),
                    ConversationItem::user(digest),
                ];
            }
        }
        super::super::to_jsonl_bytes(&items)
    }
}

/// Prompt replacement, rewinds and compaction can all request a complete
/// snapshot. Store unchanged inherited rows as runs of (destination, source,
/// count) so installing a child prompt never copies the parent transcript.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InheritedRows {
    runs: Vec<[usize; 3]>,
    image_hash: [u8; 32],
}

fn rows(bytes: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    bytes.split_inclusive(|b| *b == b'\n')
}

pub(super) fn split(base: &[u8], snapshot: &[u8]) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut locations = HashMap::<&[u8], Vec<usize>>::new();
    let source = rows(base).collect::<Vec<_>>();
    for (index, &row) in source.iter().enumerate().rev() {
        locations.entry(row).or_default().push(index);
    }
    let mut local = Vec::new();
    let mut runs: Vec<[usize; 3]> = Vec::new();
    for (index, row) in rows(snapshot).enumerate() {
        if let Some(offset) = locations.get_mut(row).and_then(Vec::pop) {
            if let Some([dest, start, len]) = runs.last_mut()
                && *dest + *len == index
                && *start + *len == offset
            {
                *len += 1;
            } else {
                runs.push([index, offset, 1]);
            }
        } else {
            local.extend_from_slice(row);
        }
    }
    if runs.is_empty() {
        return Ok(None);
    }
    let edit = InheritedRows {
        runs,
        image_hash: *blake3::hash(snapshot).as_bytes(),
    };
    Ok(Some((local, serde_json::to_vec(&edit)?)))
}

pub(super) fn restore(base: &[u8], changes: &mut [(FactKind, Vec<u8>)]) -> io::Result<()> {
    let Some(((FactKind::Edit, edit), changes)) = changes.split_last_mut() else {
        return Ok(());
    };
    let patch: InheritedRows = serde_json::from_slice(edit)?;
    let (_, snapshot) = changes
        .iter_mut()
        .find(|(kind, _)| *kind == FactKind::ChatSnapshot)
        .ok_or_else(|| invalid("missing local snapshot"))?;
    let mut local = rows(snapshot);
    let mut source = rows(base).map(Some).collect::<Vec<_>>();
    let mut restored = Vec::new();
    let mut next = 0;
    for [dest, start, count] in patch.runs {
        if dest < next || count == 0 {
            return Err(invalid("invalid inherited row range"));
        }
        while next < dest {
            restored.extend_from_slice(local.next().ok_or_else(|| invalid("missing local row"))?);
            next += 1;
        }
        let end = start
            .checked_add(count)
            .ok_or_else(|| invalid("fork row overflow"))?;
        for row in source
            .get_mut(start..end)
            .ok_or_else(|| invalid("missing inherited row"))?
        {
            restored.extend_from_slice(
                row.take()
                    .ok_or_else(|| invalid("duplicate inherited row"))?,
            );
            next += 1;
        }
    }
    for row in local {
        restored.extend_from_slice(row);
    }
    if *blake3::hash(&restored).as_bytes() != patch.image_hash {
        return Err(invalid("inherited image mismatch"));
    }
    *snapshot = restored;
    Ok(())
}

pub(super) fn inherited(
    dir: &Path,
    journal: &chain::Journal<'_>,
    depth: usize,
) -> io::Result<Option<Vec<u8>>> {
    let Some(fork) = child::original(dir, journal.frames.iter().copied())?.and_then(|c| c.fork)
    else {
        return Ok(None);
    };
    let earlier = journal
        .operations
        .get(DIGEST)
        .map(|frame| child::read_receipt(dir, frame))
        .transpose()?;
    let earlier = earlier
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .map_err(invalid)?;
    fork.render(dir, depth, earlier).map(Some)
}
