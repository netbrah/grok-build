#![no_main]

use libfuzzer_sys::fuzz_target;
use xai_grok_session_kernel::{
    chain::fold,
    frame::{Frame, JournalEntryKind, Seal},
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

    check_handovers(&data[..data.len().min(64)]);
});

fn check_handovers(steps: &[u8]) {
    let mut frames = Vec::new();
    let mut tail = Seal::default();
    for &byte in steps {
        let mut seal = tail;
        if byte & 1 != 0 {
            seal.prev_end_crc32c ^= 1;
        }
        let lease = Frame::new(
            tail.prev_gen + 1,
            tail.prev_end_seq + 1,
            JournalEntryKind::LeaseAcquired(seal),
        )
        .unwrap();
        tail = lease.seal();
        frames.push(lease);
        if byte & 2 != 0 {
            frames.push(
                Frame::new(
                    tail.prev_gen,
                    tail.prev_end_seq + 1,
                    JournalEntryKind::TurnOpened,
                )
                .unwrap(),
            );
        }
    }
    let result = fold(&frames);
    assert_eq!(result.is_ok(), steps.iter().all(|byte| byte & 1 == 0));
    if let Ok(journal) = result {
        let last_pending = steps.last().is_some_and(|byte| byte & 2 != 0);
        assert_eq!(
            journal.frames.len(),
            steps.len() + usize::from(last_pending)
        );
        for (i, frame) in journal.frames.iter().enumerate() {
            assert_eq!(frame.seq(), (i + 1) as u64);
        }
    }
}
