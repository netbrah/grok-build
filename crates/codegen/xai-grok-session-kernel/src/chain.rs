//! D-01. Discover the sealed prefixes tail-first, then replay only those prefixes.

use std::collections::BTreeMap;

use thiserror::Error;

use crate::{
    affinity::{RejectedSignature, ReplayOverlay},
    frame::{
        BranchHeadMoved, CallRef, Frame, FrameClass, FrameError, JournalEntryKind, LeaseAcquired,
        Operation, SegmentCursor, SegmentCutRef, ToolResult, TxBatch, decode_segment_until,
    },
    pairing::DeferredToolsLoaded,
};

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
    #[error("pending tool calls must be settled before advancing the branch")]
    PendingCalls,
    #[error("tool result does not match a pending call and its recovery generation")]
    InvalidResult,
    #[error("operation ID was already committed")]
    DuplicateOperation,
}

/// The physical tail may include delayed writes beyond this inclusive seal.
pub fn sealed_prefix_len(first_seq: u64, physical: usize, end_seq: u64) -> Option<usize> {
    let index = usize::try_from(end_seq.checked_sub(first_seq)?).ok()?;
    if index >= physical {
        return None;
    }
    Some(index + 1)
}

pub fn handover_valid(
    generation: u64,
    seq: u64,
    seal: SegmentCutRef,
    actual: SegmentCutRef,
) -> bool {
    seal.prev_gen < generation
        && seal.accepted_through_seq.checked_add(1) == Some(seq)
        && seal == actual
}

pub fn advance_in_band(watermark: u64, class: FrameClass) -> Option<u64> {
    watermark.checked_add(u64::from(class == FrameClass::InBand))
}

fn lease_header(frame: &Frame) -> Result<LeaseAcquired, ChainError> {
    match frame.entry() {
        JournalEntryKind::LeaseAcquired(header) => Ok(*header),
        _ => Err(ChainError::InvalidSeal),
    }
}

fn generation_cut(frames: &[&Frame]) -> Result<SegmentCutRef, ChainError> {
    let last = frames.last().ok_or(ChainError::InvalidSeal)?;
    let header = lease_header(frames[0])?;
    let base = header
        .prev_cut
        .map_or(0, |cut| cut.accepted_through_in_band_seq);
    let in_band = frames
        .iter()
        .try_fold(base, |mark, frame| advance_in_band(mark, frame.class()))
        .ok_or(ChainError::InvalidSeal)?;
    Ok(SegmentCutRef {
        prev_gen: last.generation(),
        prev_writer_uuid: header.writer_uuid,
        accepted_through_seq: last.seq(),
        accepted_through_in_band_seq: in_band,
        accepted_tail_crc32c: last.crc32c(),
    })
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
    pub tail: Option<SegmentCutRef>,
    pub head: u64,
    /// Indexed by entry ID, including root. A rewind changes only `head`.
    pub parents: Vec<u64>,
    /// A call can only finish normally in the generation that recorded it.
    pub pending: BTreeMap<CallRef, u64>,
    pub operations: BTreeMap<&'a str, &'a Frame>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct BranchView<'a> {
    pub entries: Vec<&'a TxBatch>,
    pub results: Vec<&'a ToolResult>,
    pub loads: Vec<(u64, &'a DeferredToolsLoaded)>,
    pub overlays: Vec<(u64, &'a ReplayOverlay)>,
    pub rejections: Vec<(u64, &'a RejectedSignature)>,
}

enum PendingBranchMeta<'a> {
    Loads(&'a DeferredToolsLoaded),
    Overlay(&'a ReplayOverlay),
    Rejection(&'a RejectedSignature),
}

impl<'a> Journal<'a> {
    pub fn active_branch(&self) -> BranchView<'a> {
        use JournalEntryKind as Entry;
        let mut active = vec![false; self.parents.len()];
        let mut head = self.head;
        // Entry 0 is the root sentinel (Ancestors(es, 0) = {}): never owns branch metadata.
        while head != 0 {
            active[head as usize] = true;
            head = self.parents[head as usize];
        }
        let mut view = BranchView::default();
        let mut rewound_at_head = false;
        let mut pending_after_rewind: Vec<PendingBranchMeta<'a>> = Vec::new();
        let push_meta = |view: &mut BranchView<'a>, owner: u64, meta: PendingBranchMeta<'a>| {
            match meta {
                PendingBranchMeta::Loads(loads) => view.loads.push((owner, loads)),
                PendingBranchMeta::Overlay(overlay) => view.overlays.push((owner, overlay)),
                PendingBranchMeta::Rejection(rejection) => {
                    view.rejections.push((owner, rejection));
                }
            }
        };
        for frame in &self.frames {
            match frame.entry() {
                Entry::TxBatch(batch) => {
                    head = batch.entry_id;
                    rewound_at_head = false;
                    let pending = std::mem::take(&mut pending_after_rewind);
                    if active[head as usize] {
                        for meta in pending {
                            push_meta(&mut view, head, meta);
                        }
                        view.entries.push(batch);
                        view.loads.push((head, &batch.loads));
                        view.overlays.push((head, &batch.overlays));
                    }
                }
                Entry::BranchHeadMoved(moved) => {
                    pending_after_rewind.clear();
                    head = moved.entry_id;
                    rewound_at_head = true;
                }
                Entry::ToolResult(result) if active[result.call.entry_id as usize] => {
                    view.results.push(result);
                }
                Entry::DeferredToolsLoaded(loads) if head != 0 => {
                    if rewound_at_head {
                        pending_after_rewind.push(PendingBranchMeta::Loads(loads));
                    } else if active[head as usize] {
                        view.loads.push((head, loads));
                    }
                }
                Entry::ReplayOverlayCommitted(overlay) if head != 0 => {
                    if rewound_at_head {
                        pending_after_rewind.push(PendingBranchMeta::Overlay(overlay));
                    } else if active[head as usize] {
                        view.overlays.push((head, overlay));
                    }
                }
                Entry::RejectedSignature(rejection) if head != 0 => {
                    if rewound_at_head {
                        pending_after_rewind.push(PendingBranchMeta::Rejection(rejection));
                    } else if active[head as usize] {
                        view.rejections.push((head, rejection));
                    }
                }
                _ => {}
            }
        }
        if head == self.head && head != 0 && active[head as usize] {
            for meta in pending_after_rewind {
                push_meta(&mut view, head, meta);
            }
        }
        view
    }
}

/// Tail-first raw segment decoder: reads successor `LeaseAcquired` seals first and
/// decodes each sealed predecessor only up to its `accepted_through_seq` cut,
/// so corrupt or oversized late frames past a sealed prefix never block recovery.
pub fn decode_sealed_segments(raw_segments: &[(u64, &[u8])]) -> Result<Vec<Frame>, FrameError> {
    let mut by_gen = BTreeMap::<u64, Vec<&[u8]>>::new();
    for &(generation, bytes) in raw_segments {
        by_gen.entry(generation).or_default().push(bytes);
    }
    let mut accepted_by_gen: Vec<(u64, Vec<Frame>)> = Vec::new();
    let mut seal: Option<SegmentCutRef> = None;
    for (generation, segments) in by_gen.into_iter().rev() {
        let mut gen_frames = Vec::new();
        let cut_seq = match seal {
            Some(cut) if cut.prev_gen == generation => Some(cut.accepted_through_seq),
            Some(_) => {
                // Intermediate generation between sealed predecessor and successor:
                // only empty or torn-first-frame segments may be skipped.
                for (idx, bytes) in segments.iter().enumerate() {
                    let decoded = decode_segment_until(generation, bytes, None)?;
                    if !decoded.is_empty() || idx > 0 {
                        gen_frames.extend(decoded);
                    }
                }
                if !gen_frames.is_empty() {
                    accepted_by_gen.push((generation, gen_frames));
                }
                continue;
            }
            None => None,
        };
        for bytes in segments {
            let decoded = decode_segment_until(generation, bytes, cut_seq)?;
            let reached = cut_seq.is_some_and(|cut| {
                decoded.last().is_some_and(|frame| frame.seq() >= cut)
            });
            gen_frames.extend(decoded);
            if reached {
                break;
            }
        }
        if gen_frames.is_empty() {
            continue;
        }
        if let JournalEntryKind::LeaseAcquired(header) = gen_frames[0].entry() {
            seal = header.prev_cut;
        } else {
            seal = None;
        }
        accepted_by_gen.push((generation, gen_frames));
    }
    accepted_by_gen.reverse();
    Ok(accepted_by_gen
        .into_iter()
        .flat_map(|(_, frames)| frames)
        .collect())
}

/// Input preserves physical order within each generation. Delivery across
/// generations may interleave. Any broken seal invalidates the entire read.
pub fn fold(frames: &[Frame]) -> Result<Journal<'_>, ChainError> {
    let mut disk = BTreeMap::<u64, Vec<&Frame>>::new();
    for frame in frames {
        disk.entry(frame.generation()).or_default().push(frame);
    }
    let mut generations: Vec<_> = disk.into_values().collect();
    let tail = generations
        .last()
        .map(|frames| generation_cut(frames))
        .transpose()?;
    for i in (0..generations.len()).rev() {
        let first = generations[i][0];
        let header = lease_header(first)?;
        if i == 0 {
            if header.prev_cut.is_some() || first.seq() != 1 {
                return Err(ChainError::InvalidSeal);
            }
            break;
        }
        // Empty leases have no frames. The previous populated generation is
        // mandatory, even if the cut names an older, otherwise valid prefix.
        let seal = header.prev_cut.ok_or(ChainError::InvalidSeal)?;
        let prev = &mut generations[i - 1];
        let count = sealed_prefix_len(prev[0].seq(), prev.len(), seal.accepted_through_seq)
            .ok_or(ChainError::InvalidSeal)?;
        prev.truncate(count);
        let actual = generation_cut(prev)?;
        if !handover_valid(first.generation(), first.seq(), seal, actual) {
            return Err(ChainError::InvalidSeal);
        }
    }

    let mut journal = Journal {
        tail,
        frames: Vec::new(),
        head: 0,
        parents: vec![0],
        pending: BTreeMap::new(),
        operations: BTreeMap::new(),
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
            if let Some(Operation::V1 { operation_id, .. }) = frame.operation()
                && journal.operations.insert(operation_id, frame).is_some()
            {
                return Err(ChainError::DuplicateOperation);
            }
            match frame.entry() {
                JournalEntryKind::LeaseAcquired(_) if index != 0 => {
                    return Err(ChainError::InvalidSequence);
                }
                JournalEntryKind::TurnOpened { .. }
                | JournalEntryKind::TxBatch(_)
                | JournalEntryKind::BranchHeadMoved(_)
                | JournalEntryKind::LeaseReleased
                    if !journal.pending.is_empty() =>
                {
                    return Err(ChainError::PendingCalls);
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
                    for call in &batch.calls {
                        let key = CallRef {
                            entry_id: batch.entry_id,
                            ordinal: call.ordinal,
                        };
                        journal.pending.insert(key, frame.generation());
                    }
                }
                JournalEntryKind::ToolResult(result) => {
                    let owner = journal
                        .pending
                        .remove(&result.call)
                        .ok_or(ChainError::InvalidResult)?;
                    if result.call.entry_id != journal.head
                        || result.interrupted != (owner != frame.generation())
                    {
                        return Err(ChainError::InvalidResult);
                    }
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
    use crate::frame::{INLINE_LIMIT, Payload, SEGMENT_LIMIT, ToolCall, TurnBinding};
    use JournalEntryKind as Entry;

    fn lease(generation: u64, seq: u64, prev_cut: Option<SegmentCutRef>) -> Frame {
        let header = LeaseAcquired {
            writer_uuid: [generation as u8; 16],
            prev_cut,
        };
        Frame::new(generation, seq, Entry::LeaseAcquired(header)).unwrap()
    }

    fn binding() -> TurnBinding {
        TurnBinding {
            model: "model".into(),
            effort: "high".into(),
        }
    }

    fn batch(seq: u64, id: u64, parent: u64) -> Frame {
        Frame::new(
            1,
            seq,
            Entry::TxBatch(TxBatch::new(id, parent, binding(), vec![])),
        )
        .unwrap()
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
    fn only_unanswered_calls_can_be_interrupted_after_each_crash() {
        let mut turn = TxBatch::new(1, 0, binding(), vec![]);
        turn.calls = [0, 1]
            .map(|ordinal| ToolCall {
                ordinal,
                input: Payload::new(b"request"),
            })
            .into();
        let mut disk = vec![
            lease(1, 1, None),
            Frame::new(1, 2, Entry::TxBatch(turn)).unwrap(),
        ];
        let key = |entry_id, ordinal| CallRef { entry_id, ordinal };
        let answer = |generation, seq, call, interrupted| {
            Frame::new(
                generation,
                seq,
                Entry::ToolResult(ToolResult {
                    call,
                    interrupted,
                    output: Payload::new(b"result"),
                }),
            )
            .unwrap()
        };
        let reject = |prefix: &[Frame], record, error| {
            let mut invalid = prefix.to_vec();
            invalid.push(record);
            assert_eq!(fold(&invalid), Err(error));
        };
        for orphan in [key(0, 0), key(1, 2), key(2, 0)] {
            reject(
                &disk,
                answer(1, 3, orphan, false),
                ChainError::InvalidResult,
            );
        }
        reject(
            &disk,
            answer(1, 3, key(1, 0), true),
            ChainError::InvalidResult,
        );
        disk.push(lease(2, 3, fold(&disk).unwrap().tail));
        reject(
            &disk,
            answer(2, 4, key(1, 1), false),
            ChainError::InvalidResult,
        );
        disk.push(answer(2, 4, key(1, 1), true));
        disk.push(lease(3, 5, fold(&disk).unwrap().tail));
        assert_eq!(
            fold(&disk).unwrap().pending,
            BTreeMap::from([(key(1, 0), 1)])
        );
        reject(
            &disk,
            answer(3, 6, key(1, 1), true),
            ChainError::InvalidResult,
        );
        for entry in [
            Entry::TurnOpened {
                prompt_id: "p".into(),
                input: Payload::new(b"prompt"),
            },
            Entry::TxBatch(TxBatch::new(2, 1, binding(), vec![])),
            Entry::BranchHeadMoved(BranchHeadMoved {
                entry_id: 0,
                parent_entry_id: 0,
            }),
            Entry::LeaseReleased,
        ] {
            reject(
                &disk,
                Frame::new(3, 6, entry).unwrap(),
                ChainError::PendingCalls,
            );
        }
        disk.push(answer(3, 6, key(1, 0), true));
        let journal = fold(&disk).unwrap();
        assert!(journal.pending.is_empty());
        assert_eq!(journal.active_branch().results.len(), 2);
        disk.push(Frame::new(3, 7, Entry::LeaseReleased).unwrap());
        assert!(fold(&disk).is_ok());
    }

    #[test]
    fn a_sibling_cannot_claim_an_old_result_or_inherit_branch_metadata() {
        let turn = |id| {
            let mut turn = TxBatch::new(id, 0, binding(), vec![]);
            turn.calls.push(ToolCall {
                ordinal: 4,
                input: Payload::new(b"call"),
            });
            Entry::TxBatch(turn)
        };
        let answer = |id| {
            Entry::ToolResult(ToolResult {
                call: CallRef {
                    entry_id: id,
                    ordinal: 4,
                },
                interrupted: false,
                output: Payload::new(b"ok"),
            })
        };
        let mut disk = vec![
            lease(1, 1, None),
            Frame::new(1, 2, turn(1)).unwrap(),
            Frame::new(1, 3, answer(1)).unwrap(),
            Frame::new(
                1,
                4,
                Entry::DeferredToolsLoaded(DeferredToolsLoaded {
                    names: vec!["tool".into()],
                }),
            )
            .unwrap(),
            Frame::new(
                1,
                5,
                Entry::ReplayOverlayCommitted(ReplayOverlay::default()),
            )
            .unwrap(),
            rewind(6, 0, 0),
            Frame::new(1, 7, turn(2)).unwrap(),
            Frame::new(1, 8, answer(1)).unwrap(),
        ];
        assert_eq!(fold(&disk), Err(ChainError::InvalidResult));
        disk[7] = Frame::new(1, 8, answer(2)).unwrap();
        let branch = fold(&disk).unwrap().active_branch();
        assert_eq!(branch.entries.len(), 1);
        assert_eq!(branch.results.len(), 1);
        assert_eq!(branch.results[0].call.entry_id, 2);
        assert!(branch.loads.iter().all(|(id, _)| *id == 2));
        assert!(branch.overlays.iter().all(|(id, _)| *id == 2));
        disk.push(rewind(9, 1, 0));
        let restored = fold(&disk).unwrap().active_branch();
        assert_eq!(restored.results[0].call.entry_id, 1);
        assert_eq!(restored.loads.last().unwrap().1.names, ["tool"]);
    }

    #[test]
    fn rewinds_retain_siblings_and_new_turns_must_extend_the_active_head() {
        let mut disk = vec![
            lease(1, 1, None),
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
        let first = lease(1, 1, None);
        let last = batch(2, 1, 0);
        let seal = fold(&[first.clone(), last.clone()]).unwrap().tail.unwrap();
        for damaged in [
            SegmentCutRef {
                prev_gen: 0,
                ..seal
            },
            SegmentCutRef {
                prev_writer_uuid: [9; 16],
                ..seal
            },
            SegmentCutRef {
                accepted_through_seq: 1,
                ..seal
            },
            SegmentCutRef {
                accepted_through_in_band_seq: 1,
                ..seal
            },
            SegmentCutRef {
                accepted_tail_crc32c: seal.accepted_tail_crc32c ^ 1,
                ..seal
            },
        ] {
            assert_eq!(
                fold(&[first.clone(), last.clone(), lease(3, 3, Some(damaged))]),
                Err(ChainError::InvalidSeal)
            );
        }
        for next in [lease(2, 4, Some(seal)), lease(2, 3, None)] {
            assert_eq!(
                fold(&[first.clone(), last.clone(), next]),
                Err(ChainError::InvalidSeal)
            );
        }
        assert_eq!(
            fold(&[lease(2, 3, Some(seal))]),
            Err(ChainError::InvalidSeal)
        );
        assert_eq!(
            fold(&[first, lease(2, 3, Some(seal))]),
            Err(ChainError::InvalidSeal)
        );
        assert_eq!(sealed_prefix_len(0, usize::MAX, u64::MAX), None);
        let full = SegmentCutRef {
            accepted_through_seq: u64::MAX,
            ..seal
        };
        assert!(!handover_valid(2, 0, full, full));
    }

    #[test]
    fn empty_intermediate_lease_gen_skips_only_empty_or_torn_headers() {
        use crate::frame::{FrameError, decode_segment};

        let first = lease(1, 1, None);
        let cut = fold(std::slice::from_ref(&first)).unwrap().tail;
        let second = lease(2, 2, cut);
        let third = lease(3, 2, cut);
        let line = second.encode();
        for end in 0..line.len() {
            let mut disk = vec![first.clone()];
            disk.extend(decode_segment(2, &line[..end]).unwrap());
            disk.extend(decode_segment(3, third.encode()).unwrap());
            let journal = fold(&disk).unwrap();
            assert_eq!(journal.frames, [&first, &third]);
            assert_eq!(journal.tail.unwrap().prev_gen, 3);
        }

        let mut broken = line.to_vec();
        broken[line.len() - 2] ^= 1;
        assert_eq!(
            decode_segment(2, &broken),
            Err(FrameError::ChecksumMismatch)
        );
        assert_eq!(
            decode_segment(2, third.encode()),
            Err(FrameError::CorruptFrame)
        );
        assert_eq!(
            decode_segment(2, &broken[..line.len() - 1]),
            Err(FrameError::ChecksumMismatch)
        );
        assert_eq!(
            decode_segment(2, b"bad header"),
            Err(FrameError::CorruptFrame)
        );
        for orphan in [
            second,
            Frame::new(
                2,
                2,
                Entry::SignalDelivered {
                    target_step_id: crate::frame::StepId::from("s1"),
                    key: crate::frame::SignalKey::from("k1"),
                    delivery_id: "d1".into(),
                    payload: None,
                },
            )
            .unwrap(),
        ] {
            assert_eq!(
                fold(&[first.clone(), orphan, third.clone()]),
                Err(ChainError::InvalidSeal)
            );
        }
    }

    #[test]
    fn physical_cut_keeps_out_of_band_tail_and_discards_both_delayed_classes() {
        let signal = |seq| {
            Frame::with_class(
                1,
                seq,
                FrameClass::OutOfBand,
                Entry::SignalDelivered {
                    target_step_id: crate::frame::StepId::from("s1"),
                    key: crate::frame::SignalKey::from("k1"),
                    delivery_id: format!("d{seq}"),
                    payload: None,
                },
            )
            .unwrap()
        };
        let mut disk = vec![lease(1, 1, None), batch(2, 1, 0), signal(3)];
        let cut = fold(&disk).unwrap().tail.unwrap();
        assert_eq!(
            cut,
            SegmentCutRef {
                prev_gen: 1,
                prev_writer_uuid: [1; 16],
                accepted_through_seq: 3,
                accepted_through_in_band_seq: 2,
                accepted_tail_crc32c: disk[2].crc32c(),
            }
        );
        disk.extend([signal(4), lease(3, 4, Some(cut)), batch(5, 2, 1)]);
        let journal = fold(&disk).unwrap();
        assert_eq!(journal.head, 1);
        assert_eq!(journal.frames, [&disk[0], &disk[1], &disk[2], &disk[4]]);
        let next = journal.tail.unwrap();
        assert_eq!(next.accepted_through_seq, 4);
        assert_eq!(next.accepted_through_in_band_seq, 3);
        disk.push(lease(4, 5, Some(next)));
        assert_eq!(fold(&disk).unwrap().frames.len(), 5);
        disk[4] = lease(
            3,
            4,
            Some(SegmentCutRef {
                accepted_through_in_band_seq: 3,
                ..cut
            }),
        );
        assert_eq!(fold(&disk), Err(ChainError::InvalidSeal));
        assert!(Frame::with_class(1, 2, FrameClass::OutOfBand, Entry::LeaseReleased).is_err());
    }

    #[test]
    fn reject_partial_turns_gaps_duplicate_headers_and_writes_after_release() {
        let first = lease(1, 1, None);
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
            fold(&[first, lease(1, 2, None)]),
            Err(ChainError::InvalidSequence)
        );
    }

    #[test]
    fn roll_at_sixteen_mib_then_seal_and_ignore_delayed_turns() {
        let mut cursor = SegmentCursor::default();
        let mut disk = vec![cursor.append(lease(1, 1, None)).unwrap()];
        let payload = Payload::new(&[0xff; INLINE_LIMIT]);
        let mut bytes = disk[0].encode().len();
        for id in 1..=256 {
            let batch = TxBatch::new(id, id - 1, binding(), vec![payload.clone()]);
            let frame = cursor
                .append(Frame::new(1, id + 1, Entry::TxBatch(batch)).unwrap())
                .unwrap();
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
        let end = fold(&disk).unwrap().tail.unwrap();
        let next = lease(2, end.accepted_through_seq + 1, Some(end));
        disk.push(batch(
            next.seq(),
            end.accepted_through_seq,
            end.accepted_through_seq - 1,
        ));
        disk.push(next);
        let journal = fold(&disk).unwrap();
        assert_eq!(journal.head, end.accepted_through_seq - 1);
        assert_eq!(journal.frames.len() + 1, disk.len());
        assert_eq!(journal.frames.last().unwrap().generation(), 2);
        let rolled = disk
            .iter_mut()
            .find(|f| f.prev_seg_end_crc32c().is_some())
            .unwrap();
        *rolled = Frame::new(1, rolled.seq(), rolled.entry().clone()).unwrap();
        disk.truncate(end.accepted_through_seq as usize);
        assert_eq!(fold(&disk), Err(ChainError::InvalidSegment));
    }

    #[test]
    fn decode_sealed_segments_ignores_corrupt_late_frame_after_cut_and_rejects_before_cut() {
        // F06 / P1-6: Gen 2 seals Gen 1 through seq 2; a fenced Gen 1 writer appends a bad-CRC
        // line at seq 3. Tail-first decoding must recover Gen 1..=2 + Gen 2.
        let g1_f1 = lease(1, 1, None);
        let g1_f2 = batch(2, 1, 0);
        let seal = fold(&[g1_f1.clone(), g1_f2.clone()]).unwrap().tail.unwrap();
        let g2_f1 = lease(2, 3, Some(seal));

        let mut bad_late = batch(3, 2, 1).encode().to_vec();
        let idx = bad_late.len() - 4;
        bad_late[idx] ^= 0x01;

        let mut g1_bytes = Vec::new();
        g1_bytes.extend_from_slice(g1_f1.encode());
        g1_bytes.extend_from_slice(g1_f2.encode());
        g1_bytes.extend_from_slice(&bad_late);

        let frames =
            decode_sealed_segments(&[(1, g1_bytes.as_slice()), (2, g2_f1.encode())]).unwrap();
        let journal = fold(&frames).unwrap();
        assert_eq!(journal.frames.len(), 3);
        assert_eq!(journal.head, 1);

        // Corrupting seq 2 (inside the sealed prefix) must still fail recovery.
        let mut bad_g1_f2 = g1_f2.encode().to_vec();
        let idx2 = bad_g1_f2.len() - 4;
        bad_g1_f2[idx2] ^= 0x01;
        let mut broken_prefix = Vec::new();
        broken_prefix.extend_from_slice(g1_f1.encode());
        broken_prefix.extend_from_slice(&bad_g1_f2);
        assert_eq!(
            decode_sealed_segments(&[(1, broken_prefix.as_slice()), (2, g2_f1.encode())]),
            Err(FrameError::ChecksumMismatch)
        );
    }

    #[test]
    fn active_branch_scopes_standalone_metadata_across_root_rewinds_and_sibling_forks() {
        use crate::{
            Wire,
            affinity::{RejectedSignature, ReplayAffinity},
        };
        let aff = ReplayAffinity {
            provider_id: "anthropic".into(),
            wire: Wire::Messages,
            endpoint_origin: "https://api.anthropic.com".into(),
            wire_model_id: "claude".into(),
            account_scope: "acct".into(),
            enc_affinity_pin: "pin".into(),
            responses_framing: "v1".into(),
            thinking_enabled: true,
            replay_affecting_betas: Default::default(),
        };
        let rej = |h: &str| RejectedSignature {
            block_hash: h.into(),
            target_affinity: aff.clone(),
        };

        // 1. Root rewind must not retain root-level (head=0) standalone loads/overlays/rejections.
        let root_disk = vec![
            lease(1, 1, None),
            Frame::new(
                1,
                2,
                Entry::DeferredToolsLoaded(DeferredToolsLoaded {
                    names: vec!["root_tool".into()],
                }),
            )
            .unwrap(),
            Frame::new(1, 3, Entry::RejectedSignature(rej("root_rej"))).unwrap(),
            batch(4, 1, 0),
            rewind(5, 0, 0),
        ];
        let rewound = fold(&root_disk).unwrap().active_branch();
        assert!(rewound.entries.is_empty());
        assert!(rewound.loads.is_empty());
        assert!(rewound.overlays.is_empty());
        assert!(rewound.rejections.is_empty());

        // 2. Sibling fork standalone loads/overlays/rejections must not leak into earlier sibling.
        let mut fork_disk = vec![
            lease(1, 1, None),
            batch(2, 1, 0),
            Frame::new(1, 3, Entry::RejectedSignature(rej("shared_rej"))).unwrap(),
            batch(4, 2, 1), // branch A
            rewind(5, 1, 0),
            Frame::new(
                1,
                6,
                Entry::DeferredToolsLoaded(DeferredToolsLoaded {
                    names: vec!["b_only".into()],
                }),
            )
            .unwrap(),
            Frame::new(1, 7, Entry::RejectedSignature(rej("b_rej"))).unwrap(),
            batch(8, 3, 1), // branch B
            rewind(9, 2, 1), // switch back to branch A
        ];
        let branch_a = fold(&fork_disk).unwrap().active_branch();
        assert!(
            branch_a
                .loads
                .iter()
                .all(|(_, l)| !l.names.iter().any(|n| n == "b_only")),
            "branch B standalone load leaked into branch A: {:?}",
            branch_a.loads
        );
        assert_eq!(
            branch_a
                .rejections
                .iter()
                .map(|(_, r)| r.block_hash.as_str())
                .collect::<Vec<_>>(),
            vec!["shared_rej"]
        );

        // Switching to branch B sees both shared_rej and b_only / b_rej.
        fork_disk.push(rewind(10, 3, 1));
        let branch_b = fold(&fork_disk).unwrap().active_branch();
        assert!(
            branch_b
                .loads
                .iter()
                .any(|(_, l)| l.names.iter().any(|n| n == "b_only"))
        );
        assert_eq!(
            branch_b
                .rejections
                .iter()
                .map(|(_, r)| r.block_hash.as_str())
                .collect::<Vec<_>>(),
            vec!["shared_rej", "b_rej"]
        );
    }
}
