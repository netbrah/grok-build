use super::super::{
    CHAT_HISTORY_FILE, ConversationItem, SUMMARY_FILE, SessionUpdate, SessionUpdateEnvelope,
    Summary, UPDATES_FILE,
    summary_write::{CounterOp, SummaryPatch},
    to_jsonl_bytes,
};
use super::{
    Files, SessionTranscriptReader, cas, child, compat_v1, install, invalid, optional, project,
    recovery, segment::Segment, validate_id,
};
use crate::session::storage;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use uuid::Uuid;
use xai_grok_config::session_io as fs;
use xai_grok_session_kernel::{
    chain,
    frame::{
        Blake3Hash, BranchHeadMoved, CallRef, FactKind as Kind, Frame, FrameClass,
        JournalEntryKind as Entry, LeaseAcquired, Operation, OperationFact, ParkReason, Payload,
        SegmentCutRef, StepOutcome, ToolCall, ToolResult, TurnBinding, TxBatch,
    },
    pairing::DeferredToolsLoaded,
    step_fold::{self, StepFoldState},
};

pub(crate) const DEFAULT_MAX_CRASH_RESTARTS: u8 = 2;

type Writer = Arc<Mutex<Journal>>;
#[derive(Default)]
struct WriterSlot {
    writer: Mutex<Weak<Mutex<Journal>>>,
    published: Mutex<Publication>,
}

#[derive(Default)]
enum Publication {
    #[default]
    Offline,
    Active(PathBuf),
    Unavailable,
}

type Writers = BTreeMap<PathBuf, Arc<WriterSlot>>;
static WRITERS: LazyLock<Mutex<Writers>> = LazyLock::new(Default::default);

/// All handles for a physical session share one writer. A dormant edit can
/// briefly own it, but cannot create a competing generation during a live turn.
pub(crate) struct Journal {
    slot: Arc<WriterSlot>,
    root: PathBuf,
    segment: Segment,
    files: Files,
    outputs: super::Outputs,
    inherited: Option<Vec<u8>>,
    parents: Vec<u64>,
    head: u64,
    prompt_heads: Vec<u64>,
    pending: BTreeMap<CallRef, String>,
    operations: BTreeSet<String>,
    step_state: StepFoldState,
    closed: bool,
}

type Changes = Vec<(Kind, Vec<u8>)>;

impl SessionTranscriptReader {
    /// Hooks need only the name of the active segment. Avoid decoding the
    /// transcript, or waiting on the writer's fsync, for a resident session.
    pub(crate) fn published_segment(dir: &Path) -> Option<PathBuf> {
        let key = dunce::canonicalize(dir).ok()?;
        let slot = WRITERS.lock().ok()?.get(&key).cloned();
        if let Some(slot) = slot {
            match &*slot.published.lock().ok()? {
                Publication::Active(path) => return Some(path.clone()),
                Publication::Unavailable => return None,
                Publication::Offline => {}
            }
        }
        Self::open(dir).ok()?.active
    }
}

pub(super) fn has_live_writer(dir: &Path) -> bool {
    let Ok(key) = dunce::canonicalize(dir) else {
        return false;
    };
    let Ok(slots) = WRITERS.lock() else {
        return true;
    };
    let Some(slot) = slots.get(&key) else {
        return false;
    };
    let Ok(guard) = slot.writer.lock() else {
        return true;
    };
    guard
        .upgrade()
        .is_some_and(|writer| writer.lock().map_or(true, |w| w.is_usable()))
}

impl Journal {
    pub(crate) fn is_usable(&self) -> bool {
        !self.closed && !self.segment.frozen
    }

    pub(crate) fn is_frozen(&self) -> bool {
        self.segment.frozen
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn acquire(root: &Path) -> io::Result<Writer> {
        if root
            .parent()
            .and_then(Path::parent)
            .is_some_and(|p| p.ends_with("sessions"))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "legacy sessions are read-only",
            ));
        }
        if root
            .parent()
            .and_then(Path::parent)
            .is_some_and(|p| p.ends_with("sessions-v2"))
        {
            validate_id(
                root.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default(),
            )?;
        }
        // Serialize writer acquisition with cross-process TTL expiration using an external lock (B1).
        let _dir_lock = super::lock_session_dir_for_acquire(root)?;
        fs::ensure_dir(root)?;
        let key = dunce::canonicalize(root)?;
        let mut slots = WRITERS
            .lock()
            .map_err(|_| invalid("session registry poisoned"))?;
        slots.retain(|_, slot| Arc::strong_count(slot) > 1);
        let slot = slots.entry(key).or_default().clone();
        drop(slots);
        let mut guard = slot
            .writer
            .lock()
            .map_err(|_| invalid("writer election poisoned"))?;
        if let Some(writer) = guard.upgrade()
            && writer
                .lock()
                .map_err(|_| invalid("journal poisoned"))?
                .is_usable()
        {
            return Ok(writer);
        }
        let mut session = Self::takeover(root, slot.clone())?;
        while session.interrupt_next()? {}
        let writer = Arc::new(Mutex::new(session));
        *guard = Arc::downgrade(&writer);
        Ok(writer)
    }

    fn takeover(root: &Path, slot: Arc<WriterSlot>) -> io::Result<Self> {
        for name in ["lease", "journal", "blobs"] {
            fs::ensure_dir(&root.join(name))?;
        }
        let disk = recovery::scan(root)?;
        let folded = chain::fold(&disk.frames).map_err(invalid)?;
        let released = folded
            .frames
            .last()
            .is_some_and(|f| matches!(f.entry(), Entry::LeaseReleased));
        for owner in disk.leases.iter().rev() {
            if Some(owner.generation) == folded.tail.map(|c| c.prev_gen) {
                if !released {
                    owner.require_quiescent()?;
                }
                break;
            }
            owner.require_quiescent()?;
        }
        // B2: Before sealing a successor generation, flush every accepted predecessor
        // segment and the journal directory to durable storage, then revalidate the cut
        // so a power failure can never leave a durable successor referencing unsynced bytes.
        if !disk.segments.is_empty() {
            for seg_path in &disk.segments {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(seg_path)
                    .or_else(|_| fs::open(seg_path))?;
                file.sync_all()?;
            }
            fs::sync_dir(&root.join("journal"))?;
        }
        // An owner can finish a final append and exit between discovery
        // and the process probe. Never seal a shorter pre-probe prefix.
        if disk.leases.last().is_some() {
            let stable = recovery::scan(root)?;
            if disk.leases != stable.leases || disk.frames != stable.frames {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "session changed during writer handover",
                ));
            }
        }
        let super::View {
            files,
            outputs,
            inherited,
        } = project(root, &folded, 0)?;
        let mut pending = BTreeMap::new();
        let mut prompt_heads = Vec::new();
        let mut prior = 0;
        for frame in &folded.frames {
            match frame.entry() {
                Entry::TurnOpened { .. } => prompt_heads.push(prior),
                Entry::BranchHeadMoved(moved) => {
                    prior = moved.entry_id;
                    if let Some(Operation::V1 { facts, .. }) = frame.operation()
                        && let Some(edit) = facts.iter().find(|f| f.kind == Kind::Edit)
                    {
                        prompt_heads
                            .truncate(serde_json::from_slice(&cas::resolve(root, &edit.payload)?)?);
                    }
                }
                Entry::TxBatch(batch) => {
                    prior = batch.entry_id;
                    for call in &batch.calls {
                        let key = CallRef {
                            entry_id: prior,
                            ordinal: call.ordinal,
                        };
                        if folded.pending.contains_key(&key) {
                            let call: crate::sampling::ToolCall =
                                serde_json::from_slice(&cas::resolve(root, &call.input)?)?;
                            pending.insert(key, call.id.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        let mut step_state = StepFoldState::default();
        for frame in &folded.frames {
            step_fold::apply_step_frame(&mut step_state, frame, DEFAULT_MAX_CRASH_RESTARTS)
                .map_err(invalid)?;
        }
        let last = disk.leases.last().map_or(0, |l| l.generation);
        let segment = Segment::acquire(root, last, folded.tail)?;
        let lease_frame = Frame::new(
            segment.lease.generation,
            segment.tail.accepted_through_seq,
            Entry::LeaseAcquired(LeaseAcquired {
                writer_uuid: *segment.lease.writer_uuid.as_bytes(),
                prev_cut: folded.tail,
            }),
        )
        .map_err(invalid)?;
        step_fold::apply_step_frame(&mut step_state, &lease_frame, DEFAULT_MAX_CRASH_RESTARTS)
            .map_err(invalid)?;
        let mut writer = Self {
            slot,
            root: root.to_owned(),
            segment,
            files,
            outputs,
            inherited,
            head: folded.head,
            parents: folded.parents,
            prompt_heads,
            pending,
            operations: folded.operations.keys().map(|s| s.to_string()).collect(),
            step_state,
            closed: false,
        };
        if !writer.files.contains_key(SUMMARY_FILE)
            && !writer.operations.contains(child::CONTRACT)
            && let Some(source) = compat_v1::source(root)
            && let Some((snapshot, inventory)) = optional(compat_v1::stable_read(&source))?
        {
            writer.import_files(snapshot, Some((&source, inventory)))?;
        }
        writer.refresh_publication();
        Ok(writer)
    }

    fn refresh_publication(&self) {
        let path = if self.closed {
            Publication::Offline
        } else if self.segment.frozen || !self.files.contains_key(SUMMARY_FILE) {
            Publication::Unavailable
        } else {
            Publication::Active(super::segment::path(
                &self.root,
                &self.segment.lease,
                self.segment.index,
            ))
        };
        if let Ok(mut published) = self.slot.published.lock() {
            *published = path;
        }
    }

    fn append_frame(&mut self, frame: Frame) -> io::Result<()> {
        // append verifies the new file and lease after syncing both data and directory.
        let result = self.segment.append(&self.root, frame);
        if result.is_err() {
            if self.segment.frozen {
                self.segment.lease.retire_local();
            }
            if let Ok(mut published) = self.slot.published.lock() {
                *published = Publication::Unavailable;
            }
        }
        result
    }

    // Recovery never dispatches tools. Settle one call per synced frame so
    // another crash can only leave a smaller set of unanswered calls.
    fn interrupt_next(&mut self) -> io::Result<bool> {
        let Some((&key, id)) = self.pending.first_key_value() else {
            return Ok(false);
        };
        let item = ConversationItem::tool_result_error(
            id.clone(),
            "Interrupted before a durable tool result was recorded.",
        );
        self.answer(key, &item, true, None)?;
        Ok(true)
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        if self.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.segment.sync(&self.root)
    }

    pub(super) fn register_pin(&mut self, path: PathBuf) {
        self.segment.pin = Some(path);
    }

    pub(crate) fn snapshot(&self) -> io::Result<SessionTranscriptReader> {
        self.sync()?;
        let mut files = self.files.clone();
        compat_v1::sidecars(&self.root, &mut files)?;
        Ok(SessionTranscriptReader {
            root: self.root.clone(),
            files,
            outputs: self.outputs.clone(),
            cut: Some(self.segment.tail),
            active: Some(super::segment::path(
                &self.root,
                &self.segment.lease,
                self.segment.index,
            )),
        })
    }

    fn commit(&mut self, entry: Entry, changes: Changes, id: String) -> io::Result<()> {
        self.commit_guarded(entry, changes, id, || true)
    }

    fn commit_guarded(
        &mut self,
        entry: Entry,
        changes: Changes,
        id: String,
        current: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        if self.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if self.operations.contains(&id) {
            return self.sync();
        }
        if !self.pending.is_empty()
            && matches!(
                entry,
                Entry::TxBatch(_) | Entry::BranchHeadMoved(_) | Entry::TurnOpened { .. }
            )
        {
            return Err(invalid("unanswered tool calls"));
        }
        let mut facts = Vec::with_capacity(changes.len());
        let mut inherited_rows = None;
        for (kind, bytes) in &changes {
            let payload = if *kind == Kind::ChatSnapshot
                && let Some(base) = &self.inherited
                && let Some((local, edit)) = super::lineage::split(base, bytes)?
            {
                inherited_rows = Some(edit);
                cas::persist(&self.root, &local)?
            } else {
                cas::persist(&self.root, bytes)?
            };
            facts.push(OperationFact {
                kind: *kind,
                payload,
            });
        }
        if let Some(edit) = inherited_rows {
            facts.push(OperationFact {
                kind: Kind::Edit,
                payload: cas::persist(&self.root, &edit)?,
            });
        }
        let seq = self
            .segment
            .tail
            .accepted_through_seq
            .checked_add(1)
            .ok_or_else(|| invalid("sequence overflow"))?;
        let frame = Frame::with_operation(
            self.segment.lease.generation,
            seq,
            entry,
            Operation::V1 {
                operation_id: id.clone(),
                facts,
            },
        )
        .map_err(invalid)?;
        let output = match frame.operation() {
            Some(Operation::V1 { facts, .. }) if super::is_output_key(&id) => {
                facts.first().map(|fact| fact.payload.clone())
            }
            _ => None,
        };
        // Staging blobs may block. Recheck the worker generation at the
        // writer's ordering point, before the referencing frame is admitted.
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.append_frame(frame)?;
        if let Some(output) = output {
            self.outputs.insert(id.clone(), output);
        }
        self.operations.insert(id);
        for (kind, bytes) in changes {
            let cache = match kind {
                Kind::Metadata => Some(SUMMARY_FILE),
                Kind::Usage => Some(storage::USAGE_FILE),
                _ => None,
            };
            if let Some(name) = cache
                && let Err(error) = fs::publish(&self.root.join(name), &bytes, true)
            {
                tracing::warn!(%error,name,"could not refresh session cache");
            }
            install(&mut self.files, kind, bytes);
        }
        self.refresh_publication();
        Ok(())
    }

    pub(super) fn create_child(
        &mut self,
        contract: Vec<u8>,
        fork: Option<(child::ForkRef, Vec<u8>)>,
    ) -> io::Result<SegmentCutRef> {
        if self.operations.contains(child::CONTRACT) {
            let (original, cut) = child::read_contract(&self.root)?;
            if original.bytes != contract || original.fork.as_ref() != fork.as_ref().map(|(f, _)| f)
            {
                return Err(invalid("conflicting subagent contract"));
            }
            self.sync()?;
            return Ok(cut);
        }
        if self.segment.tail.accepted_through_seq != 1 {
            return Err(invalid("subagent contract requires a fresh lease"));
        }
        let mut changes = vec![(Kind::ChildContract, contract)];
        if let Some((reference, _)) = &fork {
            changes.push((Kind::Receipt, serde_json::to_vec(reference)?));
        }
        self.commit(Entry::Standalone, changes, child::CONTRACT.to_owned())?;
        if let Some((_, base)) = fork {
            self.files
                .insert(CHAT_HISTORY_FILE.to_owned(), base.clone());
            self.inherited = Some(base);
        }
        self.sync()?;
        Ok(self.segment.tail)
    }

    pub(super) fn init_fork(&mut self, summary: &Summary, earlier: Option<&str>) -> io::Result<()> {
        if self.inherited.is_none() || self.files.contains_key(SUMMARY_FILE) {
            return Err(invalid("expected an uninitialized subagent fork"));
        }
        let fork = child::read_contract(&self.root)?
            .0
            .fork
            .ok_or_else(|| invalid("missing lineage"))?;
        if let Some(earlier) = earlier {
            if !matches!(fork.projection, child::Projection::Digest { .. }) {
                return Err(invalid("unexpected fork digest"));
            }
            let base = fork.render(&self.root, 0, Some(earlier))?;
            self.commit_receipt(
                super::lineage::DIGEST.to_owned(),
                earlier.as_bytes().to_vec(),
            )?;
            self.files
                .insert(CHAT_HISTORY_FILE.to_owned(), base.clone());
            self.inherited = Some(base);
        }
        let mut changes = vec![(Kind::Metadata, serde_json::to_vec_pretty(summary)?)];
        if let Some(usage) = fork.resume_state(&self.root, summary)? {
            changes.push((Kind::Usage, usage));
        }
        self.commit(Entry::Standalone, changes, fresh())?;
        self.sync()
    }

    pub(crate) fn record_receipt(&mut self, id: &str, bytes: Vec<u8>) -> io::Result<SegmentCutRef> {
        if !self.files.contains_key(SUMMARY_FILE) && !self.operations.contains(child::CONTRACT) {
            return Err(invalid("receipt requires an initialized owner"));
        }
        let op = child::operation(id)?;
        self.commit_receipt(op, bytes)
    }

    fn commit_receipt(&mut self, op: String, bytes: Vec<u8>) -> io::Result<SegmentCutRef> {
        if self.operations.contains(&op) {
            let (original, cut) = child::lookup(&self.root, &op)?
                .ok_or_else(|| invalid("missing accepted receipt"))?;
            if original != bytes {
                return Err(invalid("conflicting subagent receipt"));
            }
            self.sync()?;
            return Ok(cut);
        }
        self.commit(Entry::Standalone, vec![(Kind::Receipt, bytes)], op)?;
        self.sync()?;
        Ok(self.segment.tail)
    }

    pub(crate) fn publish_output(
        &mut self,
        reference: String,
        bytes: Vec<u8>,
        current: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        if !super::is_output_key(&reference) || self.operations.contains(&reference) {
            return Err(invalid("invalid or reused output reference"));
        }
        self.commit_guarded(
            Entry::Standalone,
            vec![(Kind::Receipt, bytes)],
            reference,
            current,
        )?;
        self.sync()
    }

    pub(crate) fn write(&mut self, kind: Kind, bytes: Vec<u8>) -> io::Result<()> {
        self.commit(Entry::Standalone, vec![(kind, bytes)], fresh())
    }

    pub(crate) fn put_cas_blob(&self, bytes: &[u8]) -> io::Result<Blake3Hash> {
        if self.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        cas::put_blob(&self.root, bytes)
    }

    pub(crate) fn get_cas_blob(&self, hash: &Blake3Hash) -> io::Result<Vec<u8>> {
        cas::get_blob(&self.root, hash)
    }

    pub(crate) fn resolve_step_payload(&self, payload: &Payload) -> io::Result<Vec<u8>> {
        cas::resolve(&self.root, payload)
    }

    pub(crate) fn step_state(&self) -> StepFoldState {
        self.step_state.clone()
    }

    pub(crate) fn append_step_frame(
        &mut self,
        class: FrameClass,
        entry: Entry,
        max_crash_restarts: u8,
    ) -> io::Result<StepFoldState> {
        if self.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.verify_step_entry_blobs(&entry)?;
        let seq = self
            .segment
            .tail
            .accepted_through_seq
            .checked_add(1)
            .ok_or_else(|| invalid("sequence overflow"))?;
        let frame = Frame::with_class(self.segment.lease.generation, seq, class, entry)
            .map_err(invalid)?;
        let mut next_state = self.step_state.clone();
        // Enforce DEFAULT_MAX_CRASH_RESTARTS uniformly across takeover, read_step_state,
        // and live appends so callers cannot drift from recovery bounds (F-21).
        let _ = max_crash_restarts;
        step_fold::apply_step_frame(&mut next_state, &frame, DEFAULT_MAX_CRASH_RESTARTS)
            .map_err(invalid)?;
        self.append_frame(frame)?;
        self.step_state = next_state;
        self.refresh_publication();
        Ok(self.step_state.clone())
    }

    fn verify_step_entry_blobs(&self, entry: &Entry) -> io::Result<()> {
        let check_payload = |payload: &Payload| -> io::Result<()> {
            if matches!(payload, Payload::Cas(_)) {
                cas::resolve(&self.root, payload)?;
            }
            Ok(())
        };
        match entry {
            Entry::StepIntended { args, .. } => check_payload(args)?,
            Entry::StepProgressCheckpointed {
                checkpoint_blob, ..
            } => {
                cas::get_blob(&self.root, checkpoint_blob)?;
            }
            Entry::StepOutputRecorded { output, .. } => check_payload(output)?,
            Entry::StepParked {
                reason,
                checkpoint_blob,
                ..
            } => {
                if let ParkReason::HumanInteraction {
                    prompt_payload_blob,
                    ..
                } = reason
                {
                    cas::get_blob(&self.root, prompt_payload_blob)?;
                }
                if let Some(blob) = checkpoint_blob {
                    cas::get_blob(&self.root, blob)?;
                }
            }
            Entry::SignalDelivered {
                payload: Some(payload),
                ..
            } => check_payload(payload)?,
            Entry::StepDraining {
                pending_outcome: StepOutcome::Succeeded { result: Some(p) },
                ..
            }
            | Entry::StepSettled {
                outcome: StepOutcome::Succeeded { result: Some(p) },
                ..
            } => check_payload(p)?,
            Entry::StateDocUpdated { payload, .. } => check_payload(payload)?,
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn summary(&self) -> io::Result<Summary> {
        serde_json::from_slice(
            self.files
                .get(SUMMARY_FILE)
                .ok_or(io::ErrorKind::NotFound)?,
        )
        .map_err(invalid)
    }

    pub(crate) fn modify_summary<R>(
        &mut self,
        f: impl FnOnce(&mut Summary) -> io::Result<R>,
    ) -> io::Result<R> {
        let mut summary = self.summary()?;
        let result = f(&mut summary)?;
        self.write(Kind::Metadata, serde_json::to_vec_pretty(&summary)?)?;
        Ok(result)
    }

    fn metadata(&self, patch: SummaryPatch) -> io::Result<(Kind, Vec<u8>)> {
        let mut summary = self.summary()?;
        summary.apply_patch(&patch, chrono::Utc::now());
        Ok((Kind::Metadata, serde_json::to_vec_pretty(&summary)?))
    }

    pub(crate) fn update(&mut self, update: &SessionUpdate) -> io::Result<()> {
        let envelope = SessionUpdateEnvelope::from_update(update)?;
        let id = envelope
            .params
            .pointer("/_meta/eventId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| format!("event:{s}"))
            .unwrap_or_else(fresh);
        if matches!(
            storage::rewind_step_for_update(update),
            storage::RewindStep::Rewind { .. }
        ) {
            let mut bytes = self.files.get(UPDATES_FILE).cloned().unwrap_or_default();
            bytes.extend(to_jsonl_bytes(&[envelope])?);
            let surviving = storage::filter_rewind_lines(
                std::str::from_utf8(&bytes)
                    .map_err(invalid)?
                    .lines()
                    .collect(),
            );
            let meta = self.metadata(SummaryPatch {
                record_activity: true,
                messages: Some(CounterOp::Set(surviving.len())),
                ..Default::default()
            })?;
            let mut selected = surviving.join("\n").into_bytes();
            if !selected.is_empty() {
                selected.push(b'\n');
            }
            return self.commit(
                Entry::Standalone,
                vec![(Kind::UpdatesSnapshot, selected), meta],
                id,
            );
        }
        let meta = self.metadata(SummaryPatch {
            record_activity: true,
            messages: Some(CounterOp::Increment(1)),
            ..Default::default()
        })?;
        self.commit(
            Entry::Standalone,
            vec![(Kind::Update, to_jsonl_bytes(&[envelope])?), meta],
            id,
        )
    }

    pub(crate) fn chat(&self) -> io::Result<Vec<ConversationItem>> {
        super::decode_lines(
            self.files
                .get(CHAT_HISTORY_FILE)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        )
    }

    fn chat_meta(&self, items: &[ConversationItem], replace: bool) -> io::Result<(Kind, Vec<u8>)> {
        self.metadata(SummaryPatch {
            record_activity: !replace,
            chat_messages: Some(if replace {
                CounterOp::Set(items.len())
            } else {
                CounterOp::Increment(items.len())
            }),
            chat_format_version: Some(crate::session::persistence::CHAT_FORMAT_VERSION),
            cwd_switch_bookkeeping_generation: items
                .iter()
                .filter_map(ConversationItem::working_directory_switch_generation)
                .max(),
            ..Default::default()
        })
    }

    fn answer(
        &mut self,
        key: CallRef,
        item: &ConversationItem,
        interrupted: bool,
        fence: xai_chat_state::persistence::AttemptFence,
    ) -> io::Result<()> {
        let items = std::slice::from_ref(item);
        let bytes = to_jsonl_bytes(items)?;
        let output = cas::persist(&self.root, &bytes)?;
        self.commit_guarded(
            Entry::ToolResult(ToolResult {
                call: key,
                interrupted,
                output,
            }),
            vec![(Kind::ChatAppend, bytes), self.chat_meta(items, false)?],
            format!("result:{}:{}", key.entry_id, key.ordinal),
            || fence.is_none_or(|ticket| ticket.is_current()),
        )?;
        self.pending.remove(&key);
        Ok(())
    }

    pub(crate) fn append(&mut self, items: &[ConversationItem], attempt: bool) -> io::Result<()> {
        self.append_guarded(items, attempt, None)
    }

    pub(crate) fn append_guarded(
        &mut self,
        items: &[ConversationItem],
        attempt: bool,
        fence: xai_chat_state::persistence::AttemptFence,
    ) -> io::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        if let [item @ ConversationItem::ToolResult(result)] = items
            && let Some((&key, _)) = self
                .pending
                .iter()
                .find(|(_, id)| **id == result.tool_call_id)
        {
            return self.answer(key, item, false, fence);
        }
        if fence.is_some() {
            return Err(invalid("tool result has no pending declaration"));
        }
        let bytes = to_jsonl_bytes(items)?;
        let mut id = items
            .first()
            .and_then(ConversationItem::working_directory_switch_generation)
            .map(|n| format!("cwd:{n}:{}", self.segment.tail.accepted_through_seq))
            .unwrap_or_else(fresh);
        let mut calls = Vec::new();
        let mut names = Vec::new();
        if items.iter().any(|i| i.discovery().is_some()) {
            use xai_grok_sampling_types::tool_search::invocable_names;
            let prior = self.chat()?;
            let previously = invocable_names(prior.iter().filter_map(ConversationItem::discovery));
            for (name, namespace) in invocable_names(
                prior
                    .iter()
                    .chain(items)
                    .filter_map(ConversationItem::discovery),
            ) {
                if !previously.contains(&(name, namespace)) {
                    let qualified =
                        namespace.map_or_else(|| name.to_owned(), |ns| format!("{ns}__{name}"));
                    if !names.contains(&qualified) {
                        names.push(qualified);
                    }
                }
            }
        }
        let loads = DeferredToolsLoaded { names };
        let mut new_calls = BTreeMap::new();
        let entry_id = self.parents.len() as u64;
        let mut assistant = None;
        for item in items {
            if let ConversationItem::Assistant(message) = item {
                assistant = Some(message);
                for call in &message.tool_calls {
                    let ordinal = calls.len() as u64;
                    let input = cas::persist(&self.root, &serde_json::to_vec(call)?)?;
                    calls.push(ToolCall { ordinal, input });
                    new_calls.insert(CallRef { entry_id, ordinal }, call.id.to_string());
                }
            }
        }
        let entry = if attempt || assistant.is_some() {
            let summary = self.summary()?;
            let binding = TurnBinding {
                model: assistant
                    .and_then(|m| m.model_id.clone())
                    .unwrap_or_else(|| summary.current_model_id.0.to_string()),
                effort: assistant
                    .and_then(|m| m.reasoning_effort)
                    .or(summary.reasoning_effort)
                    .map(|e| format!("{e:?}"))
                    .unwrap_or_else(|| "default".into()),
            };
            let mut batch = TxBatch::new(entry_id, self.head, binding, vec![]);
            if !calls.is_empty() {
                id = format!("intent:{}:{}", self.head, blake3::hash(&bytes));
                // Returning an ack for a previously accepted operation
                // could authorize the dispatcher to run its effects again.
                if self.operations.contains(&id) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "tool intent already recorded",
                    ));
                }
            }
            batch.calls = calls;
            batch.loads = loads;
            Entry::TxBatch(batch)
        } else if !loads.names.is_empty() {
            Entry::DeferredToolsLoaded(loads)
        } else if let [ConversationItem::User(user)] = items
            && user.synthetic_reason.is_human()
            && self.pending.is_empty()
        {
            Entry::TurnOpened {
                prompt_id: id.clone(),
                input: cas::persist(&self.root, &bytes)?,
            }
        } else {
            Entry::Standalone
        };
        let turn = matches!(entry, Entry::TurnOpened { .. });
        let batch = matches!(entry, Entry::TxBatch(_));
        self.commit(
            entry,
            vec![(Kind::ChatAppend, bytes), self.chat_meta(items, false)?],
            id,
        )?;
        if turn {
            self.prompt_heads.push(self.head);
        }
        if batch {
            self.parents.push(self.head);
            self.head = entry_id;
            self.pending = new_calls;
        }
        Ok(())
    }

    pub(crate) fn publish_compaction(
        &mut self,
        expected: &xai_chat_state::CompactionSnapshot,
        commit: xai_chat_state::persistence::CompactionCommit,
    ) -> io::Result<()> {
        use xai_chat_state::persistence::{CompactionChange, SummaryCommit};

        let source = self.chat()?;
        if !self.pending.is_empty()
            || !expected.matches(&source)
            || self.operations.contains(&commit.operation_id)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "stale compaction",
            ));
        }
        let mut changes = vec![(Kind::ChatSnapshot, to_jsonl_bytes(&commit.items)?)];
        let mut meta: Summary = serde_json::from_slice(&self.chat_meta(&commit.items, true)?.1)?;
        let entry = match commit.change {
            CompactionChange::Shake(overlay) => {
                let prior = xai_grok_sampling_types::ReplayPlan::capture(&source).watermark();
                let current =
                    xai_grok_sampling_types::ReplayPlan::capture(&commit.items).watermark();
                // System and memory rewrites advance the live prefix without
                // rewriting canonical rows. Shake must advance past both.
                if overlay.prefix_binding <= prior
                    || overlay.prefix_binding != current
                    || source.len() != commit.items.len()
                {
                    return Err(invalid("invalid shake watermark"));
                }
                Entry::ShakeOverlayCommitted(overlay)
            }
            CompactionChange::Summary(summary) => {
                let SummaryCommit {
                    checkpoint,
                    canonical,
                    native,
                    recent,
                    branch,
                    pairs,
                    file_id,
                    file,
                    marker,
                    ..
                } = *summary;
                if branch.len() != source.len() {
                    return Err(invalid("invalid compaction source"));
                }
                if let Some(note) = recent {
                    changes.push((Kind::Receipt, note.into_bytes()));
                }
                changes.push((Kind::Receipt, serde_json::to_vec(&(branch, pairs))?));
                changes.push((Kind::Receipt, canonical.into_bytes()));
                if let Some(bytes) = native {
                    changes.push((Kind::Receipt, bytes));
                }
                changes.push((Kind::Checkpoint(file_id), file));
                changes.push((Kind::Update, marker));
                meta.num_messages = meta
                    .num_messages
                    .checked_add(1)
                    .ok_or_else(|| invalid("message count overflow"))?;
                super::compaction::verify(&checkpoint, &changes)?;
                Entry::CompactionCommitted(checkpoint)
            }
        };
        changes.push((Kind::Metadata, serde_json::to_vec_pretty(&meta)?));
        self.commit_guarded(entry, changes, commit.operation_id, commit.current)
    }

    pub(crate) fn replace(
        &mut self,
        items: &[ConversationItem],
        expected: Option<&xai_chat_state::CompactionSnapshot>,
        rewind: Option<usize>,
    ) -> io::Result<()> {
        if let Some(snapshot) = expected
            && !snapshot.matches(&self.chat()?)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "stale session head",
            ));
        }
        // Settle any pending same-generation tool calls before writing the replacement
        // snapshot or BranchHeadMoved frame, so subsequent TxBatch/compaction/rewind/close
        // never wedge on stale `self.pending` entries and reopen never duplicates results.
        if !self.pending.is_empty() {
            let pending: Vec<(CallRef, String)> = self
                .pending
                .iter()
                .map(|(&key, call_id)| (key, call_id.clone()))
                .collect();
            for (key, call_id) in pending {
                let item = items
                    .iter()
                    .find(|item| {
                        matches!(item, ConversationItem::ToolResult(r) if r.tool_call_id == call_id)
                    })
                    .cloned()
                    .unwrap_or_else(|| {
                        ConversationItem::tool_result_error(
                            call_id,
                            "Interrupted before history replacement.",
                        )
                    });
                self.answer(key, &item, false, None)?;
            }
        }
        let mut changes = vec![(Kind::ChatSnapshot, to_jsonl_bytes(items)?)];
        let mut summary: Summary = serde_json::from_slice(&self.chat_meta(items, true)?.1)?;
        let entry = if let Some(target) = rewind {
            let head = self.prompt_heads.get(target).copied().unwrap_or(0);
            let parent = *self
                .parents
                .get(head as usize)
                .ok_or_else(|| invalid("unknown rewind parent"))?;
            let updates = self
                .files
                .get(UPDATES_FILE)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let lines = std::str::from_utf8(updates)
                .map_err(invalid)?
                .lines()
                .collect::<Vec<_>>();
            let keep = if target == 0 {
                0
            } else {
                storage::truncate_for_prompt_by(&lines, target - 1, |line| {
                    storage::rewind_step_for_line(line)
                })
            };
            let mut selected = lines
                .get(..keep)
                .ok_or_else(|| invalid("invalid rewind target"))?
                .join("\n")
                .into_bytes();
            if !selected.is_empty() {
                selected.push(b'\n');
            }
            summary.num_messages = keep;
            changes.push((Kind::UpdatesSnapshot, selected));
            changes.push((Kind::Edit, serde_json::to_vec(&target)?));
            Entry::BranchHeadMoved(BranchHeadMoved {
                entry_id: head,
                parent_entry_id: parent,
            })
        } else {
            Entry::Standalone
        };
        changes.push((Kind::Metadata, serde_json::to_vec_pretty(&summary)?));
        self.commit(entry, changes, fresh())?;
        if let Some(target) = rewind {
            self.head = self.prompt_heads.get(target).copied().unwrap_or(0);
            self.prompt_heads.truncate(target);
        }
        Ok(())
    }

    fn import_files(
        &mut self,
        files: Files,
        legacy: Option<(&Path, compat_v1::Inventory)>,
    ) -> io::Result<()> {
        let summary: Summary =
            serde_json::from_slice(files.get(SUMMARY_FILE).ok_or(io::ErrorKind::InvalidInput)?)?;
        validate_id(summary.info.id.0.as_ref())?;
        if self
            .root
            .parent()
            .and_then(Path::parent)
            .is_some_and(|p| p.ends_with("sessions-v2"))
            && self.root.file_name() != Some(std::ffi::OsStr::new(summary.info.id.0.as_ref()))
        {
            return Err(invalid("import identity mismatch"));
        }
        let mut digest = blake3::Hasher::new();
        for (name, bytes) in &files {
            digest
                .update(name.as_bytes())
                .update(&(bytes.len() as u64).to_le_bytes())
                .update(bytes);
        }
        let id = format!("import:{}", digest.finalize());
        if self.operations.contains(&id) {
            return self.sync();
        }
        if self.files.contains_key(SUMMARY_FILE) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let mut changes = vec![(Kind::Import, summary.info.id.0.as_bytes().to_vec())];
        for (name, bytes) in &files {
            let kind = match name.as_str() {
                SUMMARY_FILE => Kind::Metadata,
                CHAT_HISTORY_FILE => Kind::ChatSnapshot,
                UPDATES_FILE => Kind::UpdatesSnapshot,
                storage::USAGE_FILE => Kind::Usage,
                storage::ANNOUNCEMENT_STATE_FILE => Kind::Announcement,
                "rewind_points.jsonl" => Kind::Rewind,
                "events.jsonl" => Kind::Event,
                "btw_history.jsonl" => Kind::Btw,
                name if name.starts_with("compaction_checkpoints/") => {
                    let stamp = name
                        .strip_prefix("compaction_checkpoints/")
                        .and_then(|s| s.strip_suffix(".json"))
                        .ok_or_else(|| invalid("invalid checkpoint path"))?;
                    Kind::Checkpoint(*Uuid::parse_str(stamp).map_err(invalid)?.as_bytes())
                }
                name if compat_v1::SIDECARS.contains(&name)
                    || name.starts_with("workflows/")
                    || name.starts_with("compaction/") =>
                {
                    if !Path::new(name)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_)))
                    {
                        return Err(invalid("unsafe sidecar path"));
                    }
                    let path = self.root.join(name);
                    fs::ensure_dir(
                        path.parent()
                            .ok_or_else(|| invalid("invalid sidecar path"))?,
                    )?;
                    fs::publish(&path, bytes, true)?;
                    continue;
                }
                _ => return Err(invalid(format!("unknown import column {name}"))),
            };
            changes.push((kind, bytes.clone()));
        }
        // A prior crash might have staged extra files without publishing
        // the import. Do not merge them into a retry from a later snapshot.
        let mut staged = Files::new();
        compat_v1::sidecars(&self.root, &mut staged)?;
        for name in staged.keys() {
            if !files.contains_key(name) {
                fs::remove(&self.root.join(name))?;
            }
        }
        if let Some((source, inventory)) = legacy
            && source != self.root
            && (compat_v1::read(source)? != files || compat_v1::inventory(source)? != inventory)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "legacy source changed during import",
            ));
        }
        self.commit(Entry::Standalone, changes, id)
    }

    pub(crate) fn close(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        if !self.pending.is_empty() {
            return Err(invalid("closing with unanswered calls"));
        }
        let seq = self
            .segment
            .tail
            .accepted_through_seq
            .checked_add(1)
            .ok_or_else(|| invalid("sequence overflow"))?;
        let frame = Frame::new(self.segment.lease.generation, seq, Entry::LeaseReleased)
            .map_err(invalid)?;
        self.append_frame(frame)?;
        self.closed = true;
        self.refresh_publication();
        Ok(())
    }
}
impl Drop for Journal {
    fn drop(&mut self) {
        if self.close().is_err() {
            self.segment.lease.retire_local();
            if let Ok(mut published) = self.slot.published.lock() {
                *published = Publication::Offline;
            }
        }
    }
}

fn fresh() -> String {
    Uuid::new_v4().to_string()
}

pub(crate) fn import(dir: &Path, columns: Vec<(String, Vec<u8>)>) -> io::Result<()> {
    let mut files = Files::new();
    for (name, bytes) in columns {
        if files.insert(name, bytes).is_some() {
            return Err(invalid("duplicate import column"));
        }
    }
    compat_v1::normalize(&mut files)?;
    Journal::acquire(dir)?
        .lock()
        .map_err(|_| invalid("journal poisoned"))?
        .import_files(files, None)
}

#[cfg(test)]
pub(crate) fn force_roll(dir: &Path) -> io::Result<()> {
    let owner = Journal::acquire(dir)?;
    let mut w = owner.lock().map_err(|_| invalid("journal poisoned"))?;
    let first = w.segment.index;
    let chunk = vec![255; xai_grok_session_kernel::frame::INLINE_LIMIT];
    while w.segment.index == first {
        w.write(Kind::Receipt, chunk.clone())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::lease::Lease;
    use super::*;
    use crate::session::{info::Info, persistence::default_model_id};
    use agent_client_protocol as acp;
    use std::io::Write;
    use xai_grok_session_kernel::frame::{INLINE_LIMIT, LeaseAcquired, Payload, SEGMENT_LIMIT};

    fn info() -> Info {
        Info {
            id: acp::SessionId::new("journal-test"),
            cwd: "/workspace".to_owned(),
        }
    }
    fn seed(root: &Path) -> Writer {
        let writer = Journal::acquire(root).unwrap();
        let summary = Summary::new(&info(), default_model_id()).unwrap();
        writer
            .lock()
            .unwrap()
            .write(Kind::Metadata, serde_json::to_vec(&summary).unwrap())
            .unwrap();
        writer
    }

    #[test]
    fn persisted_output_is_authorized_by_the_pinned_receipt_only() {
        let dir = tempfile::tempdir().unwrap();
        let writer = seed(dir.path());
        let mut store = writer.lock().unwrap();
        let before = store.snapshot().unwrap();
        for size in [4095, INLINE_LIMIT, INLINE_LIMIT + 1] {
            let key = format!("grok-output:{}", Uuid::new_v4().simple());
            let bytes = vec![b'x'; size];
            let digest = blake3::hash(&bytes).to_hex().to_string();
            store
                .publish_output(key.clone(), bytes.clone(), || true)
                .unwrap();
            let current = SessionTranscriptReader::open(dir.path()).unwrap();
            assert_eq!(current.read_spill(&key).unwrap(), bytes);
            assert_eq!(store.snapshot().unwrap().read_spill(&key).unwrap(), bytes);
            assert!(before.read_spill(&key).is_err());
            assert!(current.read_spill(&digest).is_err());
            assert!(
                current
                    .read_spill("grok-output:00000000000000000000000000000000")
                    .is_err()
            );
            assert!(
                current
                    .read_spill(&format!("<persisted-output>{key}</persisted-output>"))
                    .is_err()
            );
            assert_eq!(
                dir.path().join(format!("blobs/{digest}.bin")).exists(),
                size > INLINE_LIMIT
            );
            assert!(store.publish_output(key, vec![0], || true).is_err());
        }
    }

    #[test]
    fn staged_lease_crash_does_not_hide_the_prior_cut_or_prevent_takeover() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let writer = seed(root);
        writer.lock().unwrap().close().unwrap();
        let initial = SessionTranscriptReader::open(root).unwrap().accepted_cut();
        fs::create_exclusive(&root.join("lease/.tmp-123-1")).unwrap();
        assert_eq!(
            SessionTranscriptReader::open(root).unwrap().accepted_cut(),
            initial
        );
        let next = Journal::acquire(root).unwrap();
        assert_eq!(next.lock().unwrap().segment.lease.generation, 2);
        assert_eq!(
            SessionTranscriptReader::open(root)
                .unwrap()
                .summary()
                .unwrap()
                .info
                .id,
            info().id
        );
    }

    #[test]
    fn published_segment_during_io_and_after_close() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let writer = seed(root);
        let mut locked = writer.lock().unwrap();
        let active = locked.segment.verify(root).unwrap();
        assert_eq!(
            SessionTranscriptReader::published_segment(root),
            Some(active.clone())
        );
        locked.close().unwrap();
        assert_eq!(
            SessionTranscriptReader::published_segment(root),
            Some(active)
        );
        drop(locked);
        let next = Journal::acquire(root).unwrap();
        let mut locked = next.lock().unwrap();
        locked.segment.frozen = true;
        assert!(locked.write(Kind::Receipt, vec![0]).is_err());
        assert!(SessionTranscriptReader::published_segment(root).is_none());
    }

    #[test]
    fn canonical_identity_and_live_lease_are_enforced() {
        for bad in ["", "../path", "a/b", "UPPER", "a.b", "é", &"a".repeat(65)] {
            assert!(validate_id(bad).is_err(), "{bad}");
        }
        validate_id(&"a0-_".repeat(16)).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let writer = seed(root);
        assert!(Arc::ptr_eq(&writer, &Journal::acquire(root).unwrap()));
        assert!(!super::super::eligible_for_expiration(root).unwrap());
        assert!(
            matches!(Journal::takeover(root, Arc::default()), Err(e) if e.kind()==io::ErrorKind::WouldBlock)
        );
        let path = writer
            .lock()
            .unwrap()
            .snapshot()
            .unwrap()
            .active_segment()
            .unwrap()
            .to_owned();
        drop(writer);
        assert!(super::super::eligible_for_expiration(root).unwrap());
        let fake = path.with_file_name(format!("journal.000001.0000.{}.jsonl", Uuid::new_v4()));
        std::fs::rename(&path, &fake).unwrap();
        assert!(SessionTranscriptReader::open(root).is_err());
    }

    #[test]
    fn segment_roll_takeover_and_inclusive_seal_ignore_corrupt_excluded_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let handle = seed(root);
        let w = handle.lock().unwrap();
        let first = w.snapshot().unwrap();
        drop(w);
        force_roll(root).unwrap();
        let mut w = handle.lock().unwrap();
        assert_eq!(w.segment.index, 1);
        let first_path = first.active_segment().unwrap();
        let size = std::fs::metadata(first_path).unwrap().len() as usize;
        assert!((SEGMENT_LIMIT - 70_000..=SEGMENT_LIMIT).contains(&size));
        let selected = ConversationItem::user("first");
        w.append(std::slice::from_ref(&selected), false).unwrap();
        w.append(&[ConversationItem::assistant("answer")], false)
            .unwrap();
        w.append(&[ConversationItem::user("discarded")], false)
            .unwrap();
        let after_roll = w.snapshot().unwrap();
        assert_ne!(after_roll.active_segment(), Some(first_path));
        let before = w.chat().unwrap();
        w.replace(
            &before[..2],
            Some(&xai_chat_state::CompactionSnapshot::of(&before)),
            Some(1),
        )
        .unwrap();
        w.close().unwrap();
        let cut = w.segment.tail;
        drop(w);
        drop(handle);
        let current = Journal::acquire(root).unwrap();
        let view = current.lock().unwrap().snapshot().unwrap();
        assert_eq!(view.accepted_cut().unwrap().prev_gen, 2);
        let mut old = fs::open_append(after_roll.active_segment().unwrap()).unwrap();
        old.write_all(b"v2 ffffffff 00000000 corrupt\n").unwrap();
        old.sync_all().unwrap();
        let disk = recovery::scan(root).unwrap();
        let header = disk.frames.last().unwrap();
        assert!(matches!(header.entry(), Entry::LeaseAcquired(h) if h.prev_cut==Some(cut)));
        let reopened = SessionTranscriptReader::open(root).unwrap();
        assert_eq!(reopened.chat_history().unwrap().len(), 2);
        assert_eq!(after_roll.chat_history().unwrap().len(), 3);
        assert_eq!(reopened.accepted_cut(), view.accepted_cut());
    }

    #[test]
    fn a_rewound_head_does_not_authorize_the_same_tool_intent_twice() {
        let temp = tempfile::tempdir().unwrap();
        let writer = seed(temp.path());
        let mut journal = writer.lock().unwrap();
        let intent = ConversationItem::assistant_tool_calls(vec![crate::sampling::ToolCall {
            id: "unique".into(),
            namespace: None,
            name: "write".into(),
            arguments: "{}".into(),
        }]);
        journal
            .append(&[ConversationItem::user("go")], false)
            .unwrap();
        journal.append(std::slice::from_ref(&intent), true).unwrap();
        journal
            .append(
                &[ConversationItem::tool_result_error("unique", "stopped")],
                false,
            )
            .unwrap();
        journal.replace(&[], None, Some(0)).unwrap();
        let before = journal.segment.tail;
        assert_eq!(
            journal.append(&[intent], true).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(journal.segment.tail, before);
        assert!(journal.pending.is_empty());
        drop(journal);
        drop(writer);
        assert!(
            SessionTranscriptReader::open(temp.path())
                .unwrap()
                .chat_history()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn losing_caches_does_not_erase_or_roll_back_an_accepted_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let writer = seed(root);
        let mut journal = writer.lock().unwrap();
        journal.write(Kind::Usage, b"{}".to_vec()).unwrap();
        journal
            .append(&[ConversationItem::user("retained")], false)
            .unwrap();
        for name in [SUMMARY_FILE, storage::USAGE_FILE] {
            fs::remove(&root.join(name)).unwrap();
        }
        let (summary, published) = SessionTranscriptReader::published_summary(root).unwrap();
        assert!(published);
        assert_eq!(summary.num_chat_messages, 1);
        let reader = SessionTranscriptReader::open(root).unwrap();
        assert_eq!(reader.bytes(storage::USAGE_FILE), Some(b"{}".as_slice()));
        assert_eq!(reader.chat_history().unwrap()[0].text_content(), "retained");
        assert!(!root.join(SUMMARY_FILE).exists());
    }

    #[test]
    fn only_an_abandoned_local_reservation_can_be_skipped_before_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::ensure_dir(&root.join("lease")).unwrap();
        let live = Lease::reserve(root, 0, None).unwrap();
        assert_eq!(
            live.require_quiescent().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        live.retire_local();

        // Missing journal directory fails between the synced reservation
        // and the first segment. Retry in this same process.
        assert!(matches!(
            Segment::acquire(root, 1, None),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        ));
        let writer = Journal::acquire(root).unwrap();
        let cut = writer.lock().unwrap().segment.tail;
        assert_eq!((cut.prev_gen, cut.accepted_through_seq), (3, 1));
        let disk = recovery::scan(root).unwrap();
        assert_eq!(disk.leases.len(), 3);
        assert_eq!(chain::fold(&disk.frames).unwrap().tail, Some(cut));
    }

    #[test]
    fn torn_header_skipped_by_successor_cannot_complete_late() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let writer = seed(root);
        let mut w = writer.lock().unwrap();
        w.close().unwrap();
        let cut = w.segment.tail;
        let skipped = Lease::reserve(root, 1, Some(1)).unwrap();
        let header = Frame::new(
            2,
            cut.accepted_through_seq + 1,
            Entry::LeaseAcquired(LeaseAcquired {
                writer_uuid: *skipped.writer_uuid.as_bytes(),
                prev_cut: Some(cut),
            }),
        )
        .unwrap();
        let mut old =
            fs::create_exclusive(&super::super::segment::path(root, &skipped, 0)).unwrap();
        let (start, rest) = header.encode().split_at(11);
        old.write_all(start).unwrap();
        old.sync_all().unwrap();
        assert_eq!(
            chain::fold(&recovery::scan(root).unwrap().frames)
                .unwrap()
                .tail,
            Some(cut)
        );
        let third = Lease::reserve(root, 2, Some(1)).unwrap();
        let successor = Segment::start(root, third, Some(cut)).unwrap();
        assert_eq!(
            chain::fold(&recovery::scan(root).unwrap().frames)
                .unwrap()
                .tail,
            Some(successor.tail)
        );
        old.write_all(rest).unwrap();
        old.sync_all().unwrap();
        assert!(matches!(recovery::scan(root),Err(e) if e.kind()==io::ErrorKind::InvalidData));
    }

    #[test]
    fn cas_threshold_failure_precedes_reference_and_corruption_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let writer = seed(root);
        let mut w = writer.lock().unwrap();
        assert!(matches!(
            cas::persist(root, &vec![1; INLINE_LIMIT]).unwrap(),
            Payload::Inline(_)
        ));
        let blob = vec![2; INLINE_LIMIT + 1];
        let path = root
            .join("blobs")
            .join(format!("{}.bin", blake3::hash(&blob)));
        let before = w.segment.tail;
        fs::publish(&path, b"unexpected", false).unwrap();
        assert!(w.write(Kind::Usage, blob.clone()).is_err());
        assert_eq!(w.segment.tail, before);
        fs::remove(&path).unwrap();
        w.write(Kind::Usage, blob.clone()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), blob);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            SessionTranscriptReader::open(root)
                .unwrap()
                .bytes("usage.json"),
            Some(blob.as_slice())
        );
        fs::publish(&path, b"corrupt", true).unwrap();
        assert!(SessionTranscriptReader::open(root).is_err());
    }

    #[test]
    fn two_calls_two_crashes_never_repeat_side_effects() {
        const STAGE: &str = "GROK_TEST_JOURNAL_CRASH_STAGE";
        const ROOT: &str = "GROK_TEST_JOURNAL_CRASH_DIR";
        if let Some(root) = std::env::var_os(ROOT) {
            let root = Path::new(&root);
            if std::env::var(STAGE).unwrap() == "intent" {
                let owner = seed(root);
                let mut w = owner.lock().unwrap();
                let calls = ["first", "second"].map(|id| xai_grok_sampling_types::ToolCall {
                    id: id.into(),
                    namespace: None,
                    name: "write".into(),
                    arguments: "{}".into(),
                });
                w.append(
                    &[ConversationItem::assistant_tool_calls(calls.to_vec())],
                    true,
                )
                .unwrap();
                let disk = recovery::scan(root).unwrap();
                assert_eq!(chain::fold(&disk.frames).unwrap().pending.len(), 2);
                for call in calls {
                    fs::publish(&root.join(call.id.as_ref()), b"executed once", false).unwrap();
                }
                std::process::exit(0)
            }
            let mut w = Journal::takeover(root, Arc::default()).unwrap();
            assert!(w.interrupt_next().unwrap());
            assert_eq!(w.pending.len(), 1);
            std::process::exit(0)
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for (stage, remaining) in [("intent", 2), ("answer", 1)] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(STAGE, stage)
                .env(ROOT, root)
                .status()
                .unwrap();
            assert!(status.success());
            let disk = recovery::scan(root).unwrap();
            assert_eq!(chain::fold(&disk.frames).unwrap().pending.len(), remaining);
        }
        let handle = Journal::acquire(root).unwrap();
        let disk = recovery::scan(root).unwrap();
        let journal = chain::fold(&disk.frames).unwrap();
        assert!(journal.pending.is_empty());
        let branch = journal.active_branch();
        assert_eq!(branch.entries.len(), 1);
        assert_eq!(branch.results.len(), 2);
        assert!(branch.results.iter().all(|r| r.interrupted));
        assert_eq!(handle.lock().unwrap().chat().unwrap().len(), 3);
        drop(handle);
        assert_eq!(
            Journal::acquire(root)
                .unwrap()
                .lock()
                .unwrap()
                .chat()
                .unwrap()
                .len(),
            3
        );
        for name in ["first", "second"] {
            assert_eq!(std::fs::read(root.join(name)).unwrap(), b"executed once");
        }
    }

    #[test]
    fn deferred_tools_loaded_before_visibility_across_separate_items() {
        use serde_json::json;
        use xai_grok_sampling_types::tool_search::ToolSearchItem;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let owner = seed(root);
        let mut w = owner.lock().unwrap();
        let discovery = |raw| ConversationItem::Discovery {
            item: ToolSearchItem::from_wire(raw).unwrap(),
        };
        let call = discovery(
            json!({"type":"tool_search_call","id":"tsc_x","call_id":"search","status":"completed","execution":"client","arguments":{"query":"inventory"}}),
        );
        let output = discovery(
            json!({"type":"tool_search_output","id":"tso_x","call_id":"search","status":"completed","execution":"client","tools":[{"type":"function","name":"inventory"}]}),
        );
        w.append(&[call], false).unwrap();
        let pin = w.snapshot().unwrap();
        w.append(&[output], false).unwrap();
        let disk = recovery::scan(root).unwrap();
        assert!(
            matches!(disk.frames.last().unwrap().entry(),Entry::DeferredToolsLoaded(loads) if loads.names==["inventory"])
        );
        assert_eq!(pin.chat_history().unwrap().len(), 1);
        assert_eq!(w.snapshot().unwrap().chat_history().unwrap().len(), 2);
    }

    #[test]
    fn replace_settles_pending_tool_calls_without_wedging_or_duplicating() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let owner = seed(root);
        let call = xai_grok_sampling_types::ToolCall {
            id: "pending-call-1".into(),
            namespace: None,
            name: "shell".into(),
            arguments: "{}".into(),
        };
        {
            let mut w = owner.lock().unwrap();
            w.append(
                &[ConversationItem::assistant_tool_calls(vec![call.clone()])],
                false,
            )
            .unwrap();
            assert!(!w.pending.is_empty());
            // F3: replace with items that do not answer `pending-call-1` must settle self.pending
            // cleanly rather than wedging subsequent TxBatch, replace, or close.
            w.replace(&[ConversationItem::user("after-cancel")], None, Some(1))
                .unwrap();
            assert!(w.pending.is_empty());
            // Follow-up TxBatch append, second replace, and clean close must all succeed.
            w.append(&[ConversationItem::assistant("next-turn")], false)
                .unwrap();
            w.replace(
                &[
                    ConversationItem::user("compacted"),
                    ConversationItem::assistant("summary"),
                ],
                None,
                None,
            )
            .unwrap();
            w.close().unwrap();
        }
        // Reopening must not emit any duplicate synthetic ToolResult for pending-call-1.
        let reopened = Journal::acquire(root).unwrap();
        let items = reopened.lock().unwrap().chat().unwrap();
        assert_eq!(items.len(), 2);
        let synthetic_results = items
            .iter()
            .filter(|i| matches!(i, ConversationItem::ToolResult(r) if r.tool_call_id == "pending-call-1"))
            .count();
        assert_eq!(synthetic_results, 0);
        // Also check when replace provides a matching ToolResult explicitly.
        {
            let mut w = reopened.lock().unwrap();
            w.append(
                &[ConversationItem::assistant_tool_calls(vec![call])],
                false,
            )
            .unwrap();
            assert!(!w.pending.is_empty());
            let answered = ConversationItem::tool_result("pending-call-1", "ok");
            w.replace(&[ConversationItem::user("kept"), answered], None, None)
                .unwrap();
            assert!(w.pending.is_empty());
            w.append(&[ConversationItem::assistant("done")], false)
                .unwrap();
            w.close().unwrap();
        }
    }

    #[test]
    fn takeover_syncs_predecessor_segments_before_sealing_successor() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        {
            let gen1 = seed(root);
            let mut w = gen1.lock().unwrap();
            w.append(&[ConversationItem::user("from-gen1")], false)
                .unwrap();
            // Simulate crash without close().
        }
        // B2: Gen 2 takeover syncs predecessor segment(s) + journal dir before sealing.
        let gen2 = Journal::acquire(root).unwrap();
        {
            let mut w = gen2.lock().unwrap();
            assert_eq!(w.chat().unwrap().len(), 1);
            w.append(&[ConversationItem::assistant("from-gen2")], false)
                .unwrap();
            w.close().unwrap();
        }
        let reader = SessionTranscriptReader::open(root).unwrap();
        let history = reader.chat_history().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].text_content(), "from-gen1");
        assert_eq!(history[1].text_content(), "from-gen2");
    }
}
