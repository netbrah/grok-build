//! D-01. Discover the sealed prefixes tail-first, then replay only those prefixes.

use std::collections::BTreeMap;

use thiserror::Error;

use crate::frame::{BranchHeadMoved, Frame, JournalEntryKind, Seal, SegmentCursor};

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ChainError {
    #[error("missing lease or damaged generation handover")]
    InvalidSeal,
    #[error("sequence gap or unexpected lease record")]
    InvalidSequence,
    #[error("invalid segment roll or previous segment checksum")]
    InvalidSegment,
    #[error("turn commit and close must share a TxBatch")]
    PartialBatch,
    #[error("unknown entry or inconsistent branch parent")]
    InvalidBranch,
}

/// The physical tail may include delayed writes beyond this inclusive seal.
pub fn sealed_prefix_len(first_seq: u64, physical: usize, end_seq: u64) -> Option<usize> {
    let index = usize::try_from(end_seq.checked_sub(first_seq)?).ok()?;
    if index >= physical {
        return None;
    }
    Some(index + 1)
}

pub fn handover_valid(generation: u64, seq: u64, seal: Seal, actual: Seal) -> bool {
    seal.prev_gen.checked_add(1) == Some(generation)
        && seal.prev_end_seq.checked_add(1) == Some(seq)
        && seal == actual
}

/// Entry zero is the root. Moving the cursor never deletes the abandoned path.
pub fn retract_cursor(parents: &[u64], moved: BranchHeadMoved) -> Option<u64> {
    let index = usize::try_from(moved.entry_id).ok()?;
    let parent = *parents.get(index)?;
    (parent == moved.parent_entry_id).then_some(moved.entry_id)
}

#[derive(Debug, Eq, PartialEq)]
pub struct Journal<'a> {
    pub frames: Vec<&'a Frame>,
    pub head: u64,
    /// Indexed by entry ID, including root. A rewind changes only `head`.
    pub parents: Vec<u64>,
}

/// Input preserves physical order within each generation. Delivery across
/// generations may interleave. Any broken seal invalidates the entire read.
pub fn fold(frames: &[Frame]) -> Result<Journal<'_>, ChainError> {
    let mut disk = BTreeMap::<u64, Vec<&Frame>>::new();
    for frame in frames {
        disk.entry(frame.generation()).or_default().push(frame);
    }
    let mut generations: Vec<_> = disk.into_values().collect();
    for i in (0..generations.len()).rev() {
        let first = generations[i][0];
        let JournalEntryKind::LeaseAcquired(seal) = first.entry() else {
            return Err(ChainError::InvalidSeal);
        };
        let actual = if i == 0 {
            Seal::default()
        } else {
            let prev = &mut generations[i - 1];
            let count = sealed_prefix_len(prev[0].seq(), prev.len(), seal.prev_end_seq)
                .ok_or(ChainError::InvalidSeal)?;
            prev.truncate(count);
            prev[count - 1].seal()
        };
        if !handover_valid(first.generation(), first.seq(), *seal, actual) {
            return Err(ChainError::InvalidSeal);
        }
    }

    let mut journal = Journal {
        frames: Vec::new(),
        head: 0,
        parents: vec![0],
    };
    for generation in generations {
        let mut segment = SegmentCursor::default();
        let mut released = false;
        for (index, frame) in generation.into_iter().enumerate() {
            if released || frame.seq() != journal.frames.len() as u64 + 1 {
                return Err(ChainError::InvalidSequence);
            }
            segment
                .accept(frame)
                .map_err(|_| ChainError::InvalidSegment)?;
            match frame.entry() {
                JournalEntryKind::LeaseAcquired(_) if index != 0 => {
                    return Err(ChainError::InvalidSequence);
                }
                JournalEntryKind::LeaseReleased => released = true,
                JournalEntryKind::TxBatch(batch) => {
                    if batch.entry_id != journal.parents.len() as u64
                        || batch.parent_entry_id != journal.head
                    {
                        return Err(ChainError::InvalidBranch);
                    }
                    journal.parents.push(batch.parent_entry_id);
                    journal.head = batch.entry_id;
                }
                JournalEntryKind::TurnCommitted | JournalEntryKind::TurnClosed => {
                    return Err(ChainError::PartialBatch);
                }
                JournalEntryKind::BranchHeadMoved(moved) => {
                    journal.head = retract_cursor(&journal.parents, *moved)
                        .ok_or(ChainError::InvalidBranch)?;
                }
                _ => {}
            }
            journal.frames.push(frame);
        }
    }
    Ok(journal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{INLINE_LIMIT, Payload, SEGMENT_LIMIT, TxBatch};
    use JournalEntryKind as Entry;

    fn lease(generation: u64, seq: u64, seal: Seal) -> Frame {
        Frame::new(generation, seq, Entry::LeaseAcquired(seal)).unwrap()
    }

    fn batch(seq: u64, id: u64, parent: u64) -> Frame {
        Frame::new(1, seq, Entry::TxBatch(TxBatch::new(id, parent, vec![]))).unwrap()
    }

    fn rewind(seq: u64, entry_id: u64, parent_entry_id: u64) -> Frame {
        Frame::new(
            1,
            seq,
            Entry::BranchHeadMoved(BranchHeadMoved {
                entry_id,
                parent_entry_id,
            }),
        )
        .unwrap()
    }

    #[test]
    fn rewinds_retain_siblings_and_new_turns_must_extend_the_active_head() {
        let mut disk = vec![
            lease(1, 1, Seal::default()),
            batch(2, 1, 0),
            batch(3, 2, 1),
            rewind(4, 1, 0),
        ];
        assert_eq!(fold(&disk).unwrap().head, 1);
        for invalid in [
            batch(5, 3, 2),
            batch(5, 2, 1),
            rewind(5, 3, 1),
            rewind(5, 2, 0),
        ] {
            disk.push(invalid);
            assert_eq!(fold(&disk), Err(ChainError::InvalidBranch));
            disk.pop();
        }
        disk.extend([batch(5, 3, 1), rewind(6, 0, 0), rewind(7, 2, 1)]);
        let journal = fold(&disk).unwrap();
        assert_eq!(journal.head, 2);
        assert_eq!(journal.parents, [0, 0, 1, 1]);
    }

    #[test]
    fn each_seal_component_and_the_original_genesis_are_required() {
        let first = lease(1, 1, Seal::default());
        let last = batch(2, 1, 0);
        let seal = last.seal();
        for next in [
            lease(
                2,
                3,
                Seal {
                    prev_gen: 0,
                    ..seal
                },
            ),
            lease(
                2,
                3,
                Seal {
                    prev_end_seq: 1,
                    ..seal
                },
            ),
            lease(
                2,
                3,
                Seal {
                    prev_end_crc32c: seal.prev_end_crc32c ^ 1,
                    ..seal
                },
            ),
            lease(2, 4, seal),
            lease(3, 3, seal),
        ] {
            assert_eq!(
                fold(&[first.clone(), last.clone(), next]),
                Err(ChainError::InvalidSeal)
            );
        }
        assert_eq!(fold(&[lease(2, 3, seal)]), Err(ChainError::InvalidSeal));
        assert_eq!(
            fold(&[first, lease(2, 3, seal)]),
            Err(ChainError::InvalidSeal)
        );
        assert_eq!(sealed_prefix_len(0, usize::MAX, u64::MAX), None);
        assert!(!handover_valid(
            1,
            1,
            Seal {
                prev_end_seq: u64::MAX,
                ..seal
            },
            seal
        ));
    }

    #[test]
    fn reject_partial_turns_gaps_duplicate_headers_and_writes_after_release() {
        let first = lease(1, 1, Seal::default());
        for record in [Entry::TurnCommitted, Entry::TurnClosed] {
            assert_eq!(
                fold(&[first.clone(), Frame::new(1, 2, record).unwrap()]),
                Err(ChainError::PartialBatch)
            );
        }
        let release = Frame::new(1, 2, Entry::LeaseReleased).unwrap();
        assert_eq!(
            fold(&[first.clone(), release, batch(3, 1, 0)]),
            Err(ChainError::InvalidSequence)
        );
        assert_eq!(
            fold(&[first.clone(), batch(3, 1, 0)]),
            Err(ChainError::InvalidSequence)
        );
        assert_eq!(
            fold(&[first, lease(1, 2, Seal::default())]),
            Err(ChainError::InvalidSequence)
        );
    }

    #[test]
    fn roll_at_sixteen_mib_then_seal_and_ignore_delayed_turns() {
        let mut cursor = SegmentCursor::default();
        let mut disk = vec![
            cursor
                .append(1, 1, Entry::LeaseAcquired(Seal::default()))
                .unwrap(),
        ];
        let payload = Payload::new(&[0xff; INLINE_LIMIT]);
        let mut bytes = disk[0].encode().len();
        for id in 1..=256 {
            let batch = TxBatch::new(id, id - 1, vec![payload.clone()]);
            let frame = cursor.append(1, id + 1, Entry::TxBatch(batch)).unwrap();
            let linked = frame.prev_seg_end_crc32c();
            if bytes + frame.encode().len() > SEGMENT_LIMIT {
                assert_eq!(linked, Some(disk.last().unwrap().crc32c()));
            } else {
                assert_eq!(linked, None);
            }
            bytes += frame.encode().len();
            disk.push(frame);
            if linked.is_some() {
                break;
            }
        }
        assert!(bytes > SEGMENT_LIMIT);
        let end = disk.last().unwrap().seal();
        let next = lease(2, end.prev_end_seq + 1, end);
        disk.push(batch(next.seq(), end.prev_end_seq, end.prev_end_seq - 1));
        disk.push(next);
        let journal = fold(&disk).unwrap();
        assert_eq!(journal.head, end.prev_end_seq - 1);
        assert_eq!(journal.frames.len() + 1, disk.len());
        assert_eq!(journal.frames.last().unwrap().generation(), 2);
        let rolled = disk
            .iter_mut()
            .find(|f| f.prev_seg_end_crc32c().is_some())
            .unwrap();
        *rolled = Frame::new(1, rolled.seq(), rolled.entry().clone()).unwrap();
        disk.truncate(end.prev_end_seq as usize);
        assert_eq!(fold(&disk), Err(ChainError::InvalidSegment));
    }
}
