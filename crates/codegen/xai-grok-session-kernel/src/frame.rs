//! A line is `v2 <8 hex length> <8 hex CRC32C> <JSON>\n`. Both fields cover the JSON bytes.

use crc::{CRC_32_ISCSI, Crc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::affinity::{RejectedSignature, ReplayAffinity, ReplayOverlay};
use crate::compaction::{CompactionCommitted, ShakeOverlayCommitted};
use crate::pairing::DeferredToolsLoaded;

pub const INLINE_LIMIT: usize = 16 * 1024;
pub const SEGMENT_LIMIT: usize = 16 * 1024 * 1024;
const HEADER: usize = 21;
const CRC32C: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CasBlobRef {
    pub blake3: String,
    pub len: u64,
}

impl CasBlobRef {
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            blake3: blake3::hash(bytes).to_hex().to_string(),
            len: bytes.len() as u64,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.blake3.len() == 64
            && self
                .blake3
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Payload {
    Inline(Vec<u8>),
    Cas(CasBlobRef),
}

impl Payload {
    /// The caller publishes any referenced blob before appending the frame.
    pub fn new(bytes: &[u8]) -> Self {
        if bytes.len() > INLINE_LIMIT {
            Self::Cas(CasBlobRef::new(bytes))
        } else {
            Self::Inline(bytes.to_vec())
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Inline(bytes) => bytes.len() <= INLINE_LIMIT,
            Self::Cas(blob) => blob.len > INLINE_LIMIT as u64 && blob.is_valid(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentCutRef {
    pub prev_gen: u64,
    pub prev_writer_uuid: [u8; 16],
    /// Physical sequence, including out-of-band writes.
    pub accepted_through_seq: u64,
    /// Cumulative count of accepted in-band frames across generations.
    pub accepted_through_in_band_seq: u64,
    pub accepted_tail_crc32c: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseAcquired {
    pub writer_uuid: [u8; 16],
    pub prev_cut: Option<SegmentCutRef>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FrameClass {
    InBand,
    OutOfBand,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchHeadMoved {
    pub entry_id: u64,
    pub parent_entry_id: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum TurnRecord {
    TurnCommitted,
    TurnClosed,
}

const COMMIT: [TurnRecord; 2] = [TurnRecord::TurnCommitted, TurnRecord::TurnClosed];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TxBatch {
    pub entry_id: u64,
    pub parent_entry_id: u64,
    pub payloads: Vec<Payload>,
    records: [TurnRecord; 2],
}

impl TxBatch {
    pub fn new(entry_id: u64, parent_entry_id: u64, payloads: Vec<Payload>) -> Self {
        Self {
            entry_id,
            parent_entry_id,
            payloads,
            records: COMMIT,
        }
    }
}

pub type Blake3Hash = [u8; 32];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum StepEffect {
    WorkflowHostCall {
        workflow_seq: u64,
        call_kind: String,
        lane_key: Blake3Hash,
    },
}

impl StepEffect {
    /// Seed each lane with its own root, then pass its preceding key on each call.
    pub fn workflow_host_call(
        previous_lane_key: Blake3Hash,
        workflow_seq: u64,
        call_kind: String,
        request_hash: Blake3Hash,
    ) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key("session-v2 WorkflowHostCall");
        hasher.update(&previous_lane_key);
        hasher.update(&workflow_seq.to_le_bytes());
        hasher.update(&request_hash);
        hasher.update(call_kind.as_bytes());
        Self::WorkflowHostCall {
            workflow_seq,
            call_kind,
            lane_key: *hasher.finalize().as_bytes(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum StepOutcome {
    Succeeded,
    Failed {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_error"
        )]
        structured_error: Option<serde_json::Value>,
    },
    Cancelled,
}

// A missing error and a recorded JSON null must round-trip separately.
fn present_error<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(d).map(Some)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingKind {
    Permission,
    Question,
    PlanApproval,
    McpElicitation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ParkReason {
    HumanInteraction {
        kind: PendingKind,
        prompt_payload_blob: Blake3Hash,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", deny_unknown_fields)]
pub enum JournalEntryKind {
    LeaseAcquired(LeaseAcquired),
    LeaseReleased,
    BindingRegistered(ReplayAffinity),
    TurnOpened,
    TurnCommitted,
    TurnClosed,
    TxBatch(TxBatch),
    BranchHeadMoved(BranchHeadMoved),
    ToolResult { call: u64, interrupted: bool },
    DeferredToolsLoaded(DeferredToolsLoaded),
    CompactionCommitted(CompactionCommitted),
    ShakeOverlayCommitted(ShakeOverlayCommitted),
    ReplayOverlayCommitted(ReplayOverlay),
    RejectedSignature(RejectedSignature),
    // Reserved Layer 4A tags.
    StepIntended { effect: StepEffect },
    StepAttemptStarted,
    StepProgressCheckpointed,
    StepOutputRecorded,
    StepParked { reason: ParkReason },
    SignalDelivered,
    StepResumed,
    StepCancelRequested,
    StepDraining,
    StepSettled { outcome: StepOutcome },
    StateDocUpdated,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    r#gen: u64,
    seq: u64,
    class: FrameClass,
    #[serde(skip_serializing_if = "Option::is_none")]
    prev_seg_end_crc32c: Option<u32>,
    entry: JournalEntryKind,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum FrameError {
    #[error("incomplete final journal line")]
    TornTail,
    #[error("corrupt v2 framing or payload")]
    CorruptFrame,
    #[error("journal checksum mismatch")]
    ChecksumMismatch,
    #[error("journal frame exceeds the segment size")]
    TooLarge,
    #[error("invalid atomic turn batch")]
    InvalidBatch,
}

/// Only validated frames can enter the fold. The encoded bytes define the seal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    body: Envelope,
    crc32c: u32,
    line: Vec<u8>,
    unlinked_len: usize,
}

impl Frame {
    pub fn new(generation: u64, seq: u64, entry: JournalEntryKind) -> Result<Self, FrameError> {
        Self::with_class(generation, seq, FrameClass::InBand, entry)
    }

    pub fn with_class(
        generation: u64,
        seq: u64,
        class: FrameClass,
        entry: JournalEntryKind,
    ) -> Result<Self, FrameError> {
        Self::build(Envelope {
            r#gen: generation,
            seq,
            class,
            prev_seg_end_crc32c: None,
            entry,
        })
    }

    fn build(mut body: Envelope) -> Result<Self, FrameError> {
        if body.r#gen == 0 || body.seq == 0 {
            return Err(FrameError::CorruptFrame);
        }
        if body.class == FrameClass::OutOfBand
            && !matches!(
                body.entry,
                JournalEntryKind::SignalDelivered | JournalEntryKind::StepCancelRequested
            )
        {
            return Err(FrameError::CorruptFrame);
        }
        match &body.entry {
            JournalEntryKind::TxBatch(batch)
                if batch.records != COMMIT || !batch.payloads.iter().all(Payload::valid) =>
            {
                return Err(FrameError::InvalidBatch);
            }
            JournalEntryKind::CompactionCommitted(c) => {
                c.validate_shape().map_err(|_| FrameError::CorruptFrame)?
            }
            _ => {}
        }
        let link = body.prev_seg_end_crc32c.take();
        let mut line = vec![0; HEADER];
        serde_json::to_writer(&mut line, &body).map_err(|_| FrameError::CorruptFrame)?;
        let unlinked_len = line.len() + 1;
        if link.is_some() {
            body.prev_seg_end_crc32c = link;
            line.truncate(HEADER);
            serde_json::to_writer(&mut line, &body).map_err(|_| FrameError::CorruptFrame)?;
        }
        if line.len() >= SEGMENT_LIMIT {
            return Err(FrameError::TooLarge);
        }
        let len = line.len() - HEADER;
        let crc32c = CRC32C.checksum(&line[HEADER..]);
        line[..HEADER].copy_from_slice(format!("v2 {len:08x} {crc32c:08x} ").as_bytes());
        line.push(b'\n');
        Ok(Self {
            body,
            crc32c,
            line,
            unlinked_len,
        })
    }

    pub fn encode(&self) -> &[u8] {
        &self.line
    }

    /// Decode exactly one line. Only a missing final newline permits tail recovery.
    pub fn decode(line: &[u8]) -> Result<Self, FrameError> {
        use FrameError::*;
        if line.len() > SEGMENT_LIMIT {
            return Err(TooLarge);
        }
        let complete = line.strip_suffix(b"\n");
        let bytes = complete.unwrap_or(line);
        if bytes.contains(&b'\n') {
            return Err(CorruptFrame);
        }
        for (i, &byte) in bytes.iter().take(HEADER).enumerate() {
            let valid = match i {
                0..=2 => byte == b"v2 "[i],
                11 | 20 => byte == b' ',
                _ => byte.is_ascii_hexdigit(),
            };
            if !valid {
                return Err(CorruptFrame);
            }
        }
        if bytes.len() < HEADER {
            return Err(if complete.is_some() {
                CorruptFrame
            } else {
                TornTail
            });
        }
        let hex = |field: &[u8]| {
            let digits = std::str::from_utf8(field).map_err(|_| CorruptFrame)?;
            u32::from_str_radix(digits, 16).map_err(|_| CorruptFrame)
        };
        let json = &bytes[HEADER..];
        let len = hex(&bytes[3..11])? as usize;
        if complete.is_none() && json.len() < len {
            if len >= SEGMENT_LIMIT - HEADER {
                return Err(TooLarge);
            }
            return Err(TornTail);
        }
        if len != json.len() {
            return Err(CorruptFrame);
        }
        if hex(&bytes[12..20])? != CRC32C.checksum(json) {
            return Err(ChecksumMismatch);
        }
        if complete.is_none() {
            return Err(TornTail);
        }
        let frame = Self::build(serde_json::from_slice(json).map_err(|_| CorruptFrame)?)?;
        if frame.encode() != line {
            return Err(CorruptFrame);
        }
        Ok(frame)
    }

    pub fn generation(&self) -> u64 {
        self.body.r#gen
    }

    pub fn seq(&self) -> u64 {
        self.body.seq
    }

    pub fn crc32c(&self) -> u32 {
        self.crc32c
    }

    pub fn prev_seg_end_crc32c(&self) -> Option<u32> {
        self.body.prev_seg_end_crc32c
    }

    pub fn entry(&self) -> &JournalEntryKind {
        &self.body.entry
    }

    pub fn class(&self) -> FrameClass {
        self.body.class
    }
}

/// An empty segment or interrupted first write contributes no generation.
/// A complete bad line must never make an orphan look like an empty lease.
pub fn decode_segment(generation: u64, bytes: &[u8]) -> Result<Vec<Frame>, FrameError> {
    if bytes.len() > SEGMENT_LIMIT {
        return Err(FrameError::TooLarge);
    }
    let mut frames = Vec::new();
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        match Frame::decode(line) {
            Ok(frame) if frame.generation() == generation => frames.push(frame),
            Ok(_) => return Err(FrameError::CorruptFrame),
            Err(FrameError::TornTail) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(frames)
}

/// A fresh cursor starts each generation. Only the first frame after a roll links segments.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SegmentCursor {
    used: usize,
    last_crc32c: u32,
}

impl SegmentCursor {
    fn link(&self, frame: &Frame) -> Option<u32> {
        (self.used + frame.unlinked_len > SEGMENT_LIMIT).then_some(self.last_crc32c)
    }

    pub fn append(&mut self, mut frame: Frame) -> Result<Frame, FrameError> {
        if let Some(link) = self.link(&frame) {
            frame.body.prev_seg_end_crc32c = Some(link);
            frame = Frame::build(frame.body)?;
        }
        self.accept(&frame)?;
        Ok(frame)
    }

    pub(crate) fn accept(&mut self, frame: &Frame) -> Result<(), FrameError> {
        let link = self.link(frame);
        if frame.body.prev_seg_end_crc32c != link {
            return Err(FrameError::CorruptFrame);
        }
        self.used = if link.is_some() { 0 } else { self.used } + frame.line.len();
        self.last_crc32c = frame.crc32c;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use JournalEntryKind::*;

    fn round_trip(entry: JournalEntryKind) {
        let frame = Frame::new(1, 2, entry).unwrap();
        assert_eq!(Frame::decode(frame.encode()).unwrap(), frame);
    }

    #[test]
    fn workflow_keys_bind_the_previous_lane_call_and_request() {
        let call = |previous, seq, kind: &str, request| {
            StepEffect::workflow_host_call(previous, seq, kind.into(), request)
        };
        let first = call([1; 32], 0, "read", [2; 32]);
        let StepEffect::WorkflowHostCall { lane_key, .. } = first;
        assert_eq!(first, call([1; 32], 0, "read", [2; 32]));
        for other in [
            call(lane_key, 0, "read", [2; 32]),
            call([1; 32], 1, "read", [2; 32]),
            call([1; 32], 0, "write", [2; 32]),
            call([1; 32], 0, "read", [3; 32]),
        ] {
            let StepEffect::WorkflowHostCall { lane_key: key, .. } = other;
            assert_ne!(key, lane_key);
        }
        round_trip(StepIntended { effect: first });
        for structured_error in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!({"__xai_workflow_host_error": "quota exceeded"})),
        ] {
            round_trip(StepSettled {
                outcome: StepOutcome::Failed { structured_error },
            });
        }
    }

    #[test]
    fn every_parked_dialog_requires_a_prompt_digest() {
        use PendingKind::*;
        for kind in [Permission, Question, PlanApproval, McpElicitation] {
            let reason = ParkReason::HumanInteraction {
                kind,
                prompt_payload_blob: *blake3::hash(b"prompt").as_bytes(),
            };
            let mut value = serde_json::to_value(&reason).unwrap();
            round_trip(StepParked { reason });
            let fields = value["HumanInteraction"].as_object_mut().unwrap();
            fields.remove("prompt_payload_blob");
            assert!(serde_json::from_value::<ParkReason>(value.clone()).is_err());
            for invalid in [serde_json::Value::Null, serde_json::json!([0, 1])] {
                value["HumanInteraction"]["prompt_payload_blob"] = invalid;
                assert!(serde_json::from_value::<ParkReason>(value.clone()).is_err());
            }
        }
    }

    #[test]
    fn only_signals_and_cancel_requests_may_bypass_in_band_ordering() {
        for event in [SignalDelivered, StepCancelRequested] {
            let frame = Frame::with_class(1, 2, FrameClass::OutOfBand, event).unwrap();
            assert_eq!(Frame::decode(frame.encode()).unwrap(), frame);
        }
        for driver in [
            StepAttemptStarted,
            StepProgressCheckpointed,
            StepOutputRecorded,
            StepResumed,
            StepDraining,
            StepSettled {
                outcome: StepOutcome::Succeeded,
            },
            StateDocUpdated,
        ] {
            let mut body = Frame::new(1, 2, driver.clone()).unwrap().body;
            body.class = FrameClass::OutOfBand;
            assert_eq!(
                Frame::with_class(1, 2, body.class, driver),
                Err(FrameError::CorruptFrame)
            );
            let json = serde_json::to_string(&body).unwrap();
            let line = format!(
                "v2 {:08x} {:08x} {json}\n",
                json.len(),
                CRC32C.checksum(json.as_bytes())
            );
            assert_eq!(
                Frame::decode(line.as_bytes()),
                Err(FrameError::CorruptFrame)
            );
        }
    }

    #[test]
    fn header_covers_exact_json_bytes_with_castagnoli_crc() {
        assert_eq!(CRC32C.checksum(b"123456789"), 0xe306_9283);
        let frame = Frame::new(9, 11, TurnOpened).unwrap();
        let json = r#"{"gen":9,"seq":11,"class":"InBand","entry":{"kind":"TurnOpened"}}"#;
        let expected = format!(
            "v2 {:08x} {:08x} {json}\n",
            json.len(),
            CRC32C.checksum(json.as_bytes())
        );
        assert_eq!(frame.encode(), expected.as_bytes());
        for end in 0..expected.len() {
            assert_eq!(
                Frame::decode(&expected.as_bytes()[..end]),
                Err(FrameError::TornTail)
            );
        }
        for idx in [0, 3, 11, HEADER] {
            let mut line = frame.encode().to_vec();
            line[idx] ^= 1;
            let error = if idx == HEADER {
                FrameError::ChecksumMismatch
            } else {
                FrameError::CorruptFrame
            };
            assert_eq!(Frame::decode(&line), Err(error));
        }
        assert_eq!(
            Frame::decode(&expected.repeat(2).into_bytes()),
            Err(FrameError::CorruptFrame)
        );
    }

    #[test]
    fn spill_is_strict_for_text_and_binary_and_rejects_wrong_storage() {
        for byte in [b'a', 0xff] {
            let small = vec![byte; INLINE_LIMIT];
            let large = vec![byte; INLINE_LIMIT + 1];
            assert_eq!(Payload::new(&small), Payload::Inline(small.clone()));
            assert_eq!(Payload::new(&large), Payload::Cas(CasBlobRef::new(&large)));
            for bad in [
                Payload::Inline(large),
                Payload::Cas(CasBlobRef::new(&small)),
            ] {
                let batch = super::TxBatch::new(1, 0, vec![bad]);
                assert_eq!(
                    Frame::new(1, 2, TxBatch(batch)),
                    Err(FrameError::InvalidBatch)
                );
            }
        }
    }

    #[test]
    fn valid_checksum_cannot_hide_a_partial_or_reordered_batch() {
        let batch = super::TxBatch::new(1, 0, vec![]);
        let frame = Frame::new(1, 2, TxBatch(batch)).unwrap();
        let json = std::str::from_utf8(&frame.encode()[HEADER..frame.encode().len() - 1]).unwrap();
        for bad in [r#""TurnCommitted""#, r#""TurnClosed","TurnCommitted""#] {
            let changed = json.replace(r#""TurnCommitted","TurnClosed""#, bad);
            let line = format!(
                "v2 {:08x} {:08x} {changed}\n",
                changed.len(),
                CRC32C.checksum(changed.as_bytes())
            );
            assert!(Frame::decode(line.as_bytes()).is_err());
        }
    }

    #[test]
    fn segment_roll_uses_the_previous_crc_only_after_the_last_byte() {
        let size = Frame::new(1, 2, TurnOpened).unwrap().encode().len();
        let mut cursor = SegmentCursor {
            used: SEGMENT_LIMIT - size,
            last_crc32c: 17,
        };
        let last = cursor
            .append(Frame::new(1, 2, TurnOpened).unwrap())
            .unwrap();
        assert_eq!(last.prev_seg_end_crc32c(), None);
        let full = cursor;
        let next = cursor
            .append(Frame::new(1, 3, LeaseReleased).unwrap())
            .unwrap();
        assert_eq!(next.prev_seg_end_crc32c(), Some(last.crc32c()));
        assert_eq!(cursor.used, next.encode().len());
        let mut reader = full;
        let unlinked = Frame::new(1, 3, LeaseReleased).unwrap();
        assert!(reader.accept(&unlinked).is_err());
        let mut damaged = next.body.clone();
        damaged.prev_seg_end_crc32c = Some(last.crc32c() ^ 1);
        assert!(reader.accept(&Frame::build(damaged).unwrap()).is_err());
        reader
            .accept(&Frame::decode(next.encode()).unwrap())
            .unwrap();
        assert_eq!(cursor, reader);
    }
}
