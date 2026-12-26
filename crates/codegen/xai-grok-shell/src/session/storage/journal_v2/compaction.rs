//! The chat snapshot remains a plain 3B projection. Receipts bind it to the
//! independent replay cursors and to the exact recent note on cold installs.
use super::{ConversationItem, FactKind, decode_lines, invalid};
use std::io;
use xai_grok_session_kernel::compaction::{CompactionCommitted, cold_summary, project};
use xai_grok_session_kernel::frame::CasBlobRef;

type Branch = (Vec<u64>, Vec<(u64, u64)>);

pub(super) fn verify(
    checkpoint: &CompactionCommitted,
    changes: &[(FactKind, Vec<u8>)],
) -> io::Result<()> {
    checkpoint.validate_shape().map_err(invalid)?;
    let Some((FactKind::ChatSnapshot, snapshot)) = changes.first() else {
        return Err(invalid("missing compacted snapshot"));
    };
    let mut receipts = changes
        .iter()
        .filter_map(|(kind, bytes)| (*kind == FactKind::Receipt).then_some(bytes.as_slice()))
        .rev();
    let missing = || invalid("missing compaction receipt");
    if let Some(native) = &checkpoint.native_compaction_blob {
        let bytes = receipts.next().ok_or_else(missing)?;
        if &CasBlobRef::new(bytes) != native {
            return Err(invalid("native compaction receipt mismatch"));
        }
    }
    let canonical = receipts.next().ok_or_else(missing)?;
    if checkpoint.canonical_summary_blob != Some(CasBlobRef::new(canonical)) {
        return Err(invalid("canonical compaction receipt mismatch"));
    }
    let (branch, pairs): Branch = serde_json::from_slice(receipts.next().ok_or_else(missing)?)?;
    for expected in [
        &checkpoint.canonical_summary_blob,
        &checkpoint.native_compaction_blob,
    ]
    .into_iter()
    .flatten()
    {
        let view = project(
            &branch,
            &pairs,
            std::slice::from_ref(checkpoint),
            &checkpoint.source_binding,
            |blob| blob == expected,
        )
        .map_err(invalid)?;
        if view.blob != Some(expected)
            || (Some(expected) == checkpoint.canonical_summary_blob.as_ref()
                && checkpoint.base_seq != (branch.len() - view.tail.len()) as u64)
        {
            return Err(invalid("invalid compaction cursor"));
        }
    }
    if let Some(note) = receipts.next() {
        let anchor = cold_summary("", std::str::from_utf8(note).map_err(invalid)?);
        let rows: Vec<ConversationItem> = decode_lines(snapshot)?;
        if !canonical.ends_with(anchor.as_bytes())
            || !rows.iter().any(|row| row.text_content().contains(&anchor))
            || receipts.next().is_some()
        {
            return Err(invalid("recent state lost during compaction"));
        }
    }
    Ok(())
}
