#![no_main]

use libfuzzer_sys::fuzz_target;
use xai_grok_session_kernel::{
    chain::fold,
    frame::{Frame, FrameClass, JournalEntryKind, LeaseAcquired, SegmentCutRef, decode_segment},
};

fuzz_target!(|data: &[u8]| {
    let mut frames = Vec::new();
    for line in data.split_inclusive(|&b| b == b'\n') {
        if let Ok(frame) = Frame::decode(line) {
            assert_eq!(frame.encode(), line);
            frames.push(frame);
        }
    }
    let _ = fold(&frames);
    if let Ok(segment) = decode_segment(1, data) {
        let _ = fold(&segment);
    }

    check_handovers(&data[..data.len().min(64)]);
});

fn check_handovers(steps: &[u8]) {
    let mut frames = Vec::new();
    let mut tail: Option<SegmentCutRef> = None;
    let mut generation = 0;
    let mut seq = 0;
    let mut valid = true;
    for (i, &byte) in steps.iter().enumerate() {
        generation += 1 + u64::from(byte & 4 != 0);
        seq += 1;
        let writer_uuid = [byte; 16];
        let mut prev_cut = tail;
        if let Some(cut) = &mut prev_cut {
            if byte & 1 != 0 {
                valid = false;
                match byte >> 6 {
                    0 => cut.accepted_tail_crc32c ^= 1,
                    1 => cut.prev_gen ^= 1,
                    2 => cut.prev_writer_uuid[0] ^= 1,
                    _ => cut.accepted_through_in_band_seq ^= 1,
                }
            }
        }
        let header = LeaseAcquired {
            writer_uuid,
            prev_cut,
        };
        frames.push(Frame::new(generation, seq, JournalEntryKind::LeaseAcquired(header)).unwrap());
        if byte & 8 != 0 {
            seq += 1;
            frames.push(
                Frame::with_class(
                    generation,
                    seq,
                    FrameClass::OutOfBand,
                    JournalEntryKind::SignalDelivered {
                        target_step_id: xai_grok_session_kernel::frame::StepId::from("s1"),
                        key: xai_grok_session_kernel::frame::SignalKey::from("k1"),
                        delivery_id: "d1".into(),
                        payload: None,
                    },
                )
                .unwrap(),
            );
        }
        tail = Some(SegmentCutRef {
            prev_gen: generation,
            prev_writer_uuid: writer_uuid,
            accepted_through_seq: seq,
            accepted_through_in_band_seq: i as u64 + 1,
            accepted_tail_crc32c: frames.last().unwrap().crc32c(),
        });
        if byte & 2 != 0 {
            frames.push(
                Frame::new(
                    generation,
                    seq + 1,
                    JournalEntryKind::TurnOpened {
                        prompt_id: "p".into(),
                        input: xai_grok_session_kernel::frame::Payload::new(b"input"),
                    },
                )
                .unwrap(),
            );
        }
    }
    let result = fold(&frames);
    assert_eq!(result.is_ok(), valid);
    if let Ok(journal) = result {
        let last_pending = steps.last().is_some_and(|byte| byte & 2 != 0);
        assert_eq!(
            journal.frames.len(),
            seq as usize + usize::from(last_pending)
        );
        for (i, frame) in journal.frames.iter().enumerate() {
            assert_eq!(frame.seq(), (i + 1) as u64);
        }
    }
}
