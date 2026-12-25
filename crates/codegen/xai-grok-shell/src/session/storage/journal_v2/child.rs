//! The operation ID namespaces distinguish lifecycle receipts from output grants
//! and compaction receipts. Only the lease holder can admit a new operation.
use super::{Journal, SessionTranscriptReader, cas, invalid, recovery, retry_cut};
use std::io;
use std::path::Path;
use xai_grok_session_kernel::{
    chain,
    frame::{FactKind, Frame, JournalEntryKind as Entry, Operation, SegmentCutRef},
};

pub(crate) use super::lineage::{ForkRef, Projection, pin};

pub(super) const CONTRACT: &str = "subagent-contract:v1";
const RECEIPT: &str = "subagent-receipt:v1:";

pub(super) fn operation(id: &str) -> io::Result<String> {
    if id.is_empty() || id.len() > 1024 || id.chars().any(char::is_control) {
        return Err(invalid("invalid subagent receipt ID"));
    }
    Ok(format!("{RECEIPT}{id}"))
}

async fn blocking<T: Send + 'static>(
    dir: &Path,
    f: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        SessionTranscriptReader::check_marker(&dir)?;
        f(&dir)
    })
    .await
    .map_err(io::Error::other)?
}

/// The contract and its optional lineage are one operation. The first cut
/// remains its identity even if a later generation takes over the child.
pub(crate) async fn create(
    dir: &Path,
    contract: Vec<u8>,
    fork: Option<ForkRef>,
) -> io::Result<SegmentCutRef> {
    blocking(dir, move |dir| {
        if contract.is_empty() {
            return Err(invalid("empty subagent contract"));
        }
        if let Some((_, false)) = super::optional(SessionTranscriptReader::published_summary(dir))?
        {
            return Err(invalid(
                "subagent identity already belongs to a legacy session",
            ));
        }
        let inherited = fork
            .as_ref()
            .map(|f| {
                f.tool_state(dir)?;
                f.render(dir, 0, None)
            })
            .transpose()?;
        let writer = Journal::acquire(dir)?;
        let mut writer = writer.lock().map_err(|_| invalid("journal poisoned"))?;
        writer.create_child(contract, fork.zip(inherited))
    })
    .await
}

pub(super) struct Contract {
    pub bytes: Vec<u8>,
    pub fork: Option<ForkRef>,
}

/// No later lease, metadata record or second contract can confer authority.
pub(super) fn original<'a>(
    root: &Path,
    frames: impl Iterator<Item = &'a Frame>,
) -> io::Result<Option<Contract>> {
    let mut contract = None;
    for frame in frames {
        let Some(Operation::V1 {
            operation_id,
            facts,
        }) = frame.operation()
        else {
            continue;
        };
        if operation_id != CONTRACT && !facts.iter().any(|f| f.kind == FactKind::ChildContract) {
            continue;
        }
        let (fact, lineage) = facts
            .split_first()
            .ok_or_else(|| invalid("missing subagent contract"))?;
        if frame.seq() != 2
            || !matches!(frame.entry(), Entry::Standalone)
            || operation_id != CONTRACT
            || fact.kind != FactKind::ChildContract
            || contract.is_some()
        {
            return Err(invalid("misplaced subagent contract"));
        }
        let fork = match lineage {
            [] => None,
            [reference] if reference.kind == FactKind::Receipt => Some(serde_json::from_slice(
                &cas::resolve(root, &reference.payload)?,
            )?),
            _ => return Err(invalid("invalid subagent contract lineage")),
        };
        let bytes = cas::resolve(root, &fact.payload)?;
        if bytes.is_empty() {
            return Err(invalid("empty subagent contract"));
        }
        contract = Some(Contract { bytes, fork });
    }
    Ok(contract)
}

fn cut_at(frames: &[Frame], seq: u64) -> io::Result<SegmentCutRef> {
    let end = usize::try_from(seq).map_err(invalid)?;
    let prefix = frames
        .get(..end)
        .ok_or_else(|| invalid("missing journal prefix"))?;
    chain::fold(prefix)
        .map_err(invalid)?
        .tail
        .ok_or_else(|| invalid("missing journal cut"))
}

pub(super) fn read_contract(dir: &Path) -> io::Result<(Contract, SegmentCutRef)> {
    let disk = retry_cut(|| recovery::scan(dir))?;
    let contract = original(dir, disk.frames.iter())?.ok_or(io::ErrorKind::NotFound)?;
    Ok((contract, cut_at(&disk.frames, 2)?))
}

pub(crate) async fn contract(dir: &Path) -> io::Result<(Vec<u8>, SegmentCutRef)> {
    blocking(dir, |dir| {
        let (contract, cut) = read_contract(dir)?;
        if let Some(fork) = &contract.fork {
            fork.tool_state(dir)?;
            fork.selected(dir, 0)?;
        }
        Ok((contract.bytes, cut))
    })
    .await
}

/// Get the frozen input, even before the explicit child open publishes a
/// summary. A missing contract is distinct from an accepted non-fork.
pub(crate) async fn fork(dir: &Path) -> io::Result<Option<ForkRef>> {
    blocking(dir, |dir| Ok(read_contract(dir)?.0.fork)).await
}

pub(crate) async fn init_fork(
    dir: &Path,
    summary: super::Summary,
    earlier: Option<String>,
) -> io::Result<()> {
    blocking(dir, move |dir| {
        SessionTranscriptReader::check_identity(dir, &summary, true)?;
        let writer = Journal::acquire(dir)?;
        let mut writer = writer.lock().map_err(|_| invalid("journal poisoned"))?;
        writer.init_fork(&summary, earlier.as_deref())
    })
    .await
}

pub(crate) async fn record(dir: &Path, id: &str, bytes: Vec<u8>) -> io::Result<SegmentCutRef> {
    let id = id.to_owned();
    blocking(dir, move |dir| {
        // Receipt recovery must never create a session for a missing intent.
        if retry_cut(|| recovery::scan(dir))?
            .frames
            .iter()
            .all(|frame| frame.operation().is_none())
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        let writer = Journal::acquire(dir)?;
        let mut writer = writer.lock().map_err(|_| invalid("journal poisoned"))?;
        writer.record_receipt(&id, bytes)
    })
    .await
}

pub(super) fn read_receipt(root: &Path, frame: &Frame) -> io::Result<Vec<u8>> {
    let Some(Operation::V1 { facts, .. }) = frame.operation() else {
        return Err(invalid("missing subagent receipt"));
    };
    let [fact] = facts.as_slice() else {
        return Err(invalid("invalid subagent receipt"));
    };
    if fact.kind != FactKind::Receipt || !matches!(frame.entry(), Entry::Standalone) {
        return Err(invalid("invalid subagent receipt"));
    }
    cas::resolve(root, &fact.payload)
}

fn operation_frame<'a>(frames: &'a [Frame], op: &str) -> Option<&'a Frame> {
    frames.iter().find(|frame| {
        matches!(frame.operation(),
        Some(Operation::V1 { operation_id, .. }) if operation_id == op)
    })
}

pub(super) fn lookup(dir: &Path, op: &str) -> io::Result<Option<(Vec<u8>, SegmentCutRef)>> {
    let disk = retry_cut(|| recovery::scan(dir))?;
    let Some(frame) = operation_frame(&disk.frames, op) else {
        return Ok(None);
    };
    let cut = cut_at(&disk.frames, frame.seq())?;
    Ok(Some((read_receipt(dir, frame)?, cut)))
}

pub(crate) async fn receipt_with_cut(
    dir: &Path,
    id: &str,
) -> io::Result<Option<(Vec<u8>, SegmentCutRef)>> {
    let op = operation(id)?;
    blocking(dir, move |dir| lookup(dir, &op)).await
}

pub(crate) async fn receipt(dir: &Path, id: &str) -> io::Result<Option<Vec<u8>>> {
    Ok(receipt_with_cut(dir, id).await?.map(|(bytes, _)| bytes))
}

pub(crate) fn receipt_sync(dir: &Path, id: &str) -> io::Result<Option<Vec<u8>>> {
    SessionTranscriptReader::check_marker(dir)?;
    let op = operation(id)?;
    let disk = retry_cut(|| recovery::scan(dir))?;
    operation_frame(&disk.frames, &op)
        .map(|frame| read_receipt(dir, frame))
        .transpose()
}

pub(crate) async fn receipts(dir: &Path) -> io::Result<Vec<(String, Vec<u8>)>> {
    blocking(dir, |dir| {
        let disk = retry_cut(|| recovery::scan(dir))?;
        let mut records = Vec::new();
        for frame in &disk.frames {
            if let Some(Operation::V1 { operation_id, .. }) = frame.operation()
                && let Some(id) = operation_id.strip_prefix(RECEIPT)
            {
                records.push((id.to_owned(), read_receipt(dir, frame)?));
            }
        }
        Ok(records)
    })
    .await
}
