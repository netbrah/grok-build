#![allow(dead_code)]

#[path = "../kernel/wake_count.rs"]
mod wake_count;

#[cfg(kani)]
mod proofs {
    use super::wake_count::{count_nonempty_lines, recount_num_messages};

    /// Spec, written without a state machine: find each '\n'-delimited segment [start, end) and
    /// count it when any byte in it is non-whitespace (ASCII whitespace: space \t \n \x0b \x0c \r).
    fn oracle(bytes: &[u8]) -> usize {
        let mut n = 0;
        let mut start = 0;
        while start <= bytes.len() {
            let mut end = start;
            while end < bytes.len() && bytes[end] != b'\n' {
                end += 1;
            }
            let mut k = start;
            let mut any = false;
            while k < end {
                if !matches!(bytes[k], b' ' | b'\t' | b'\x0b' | b'\x0c' | b'\r') {
                    any = true;
                }
                k += 1;
            }
            if any {
                n += 1;
            }
            start = end + 1;
        }
        n
    }

    fn check_count<const N: usize>() {
        let buf: [u8; N] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= N);
        for i in 0..N {
            kani::assume(buf[i] < 128);
        }
        // ASCII by the assumes above; skips core's utf8 validation loop (the part CBMC chokes on).
        let text = unsafe { core::str::from_utf8_unchecked(&buf[..len]) };
        assert_eq!(count_nonempty_lines(text), oracle(&buf[..len]));
        kani::cover!(oracle(&buf[..len]) >= 2);
        kani::cover!(len == N && oracle(&buf[..len]) == 0);
    }

    /// H1: every ASCII text up to N bytes: the kernel count equals the record count.
    #[kani::proof]
    #[kani::unwind(10)]
    fn h1_n6() {
        check_count::<6>();
    }
    #[kani::proof]
    #[kani::unwind(14)]
    fn h1_n10() {
        check_count::<10>();
    }

    /// H2: ruling A at the wake-abort site. updates.jsonl holds `p` prior records, optional
    /// blank/whitespace lines, CRLF or LF endings, an optional trailing newline, and the wake's
    /// own prompt record appended or not (the ul in {P, W} interleaving of SpawnWakeN). The
    /// summary's prior value `before` is any usize. The restored count is exactly the records.
    fn wake_abort(consistent_prior: bool) {
        let p: usize = kani::any();
        kani::assume(p <= 3);
        let appended: bool = kani::any();
        let crlf: bool = kani::any();
        let blank_mid: bool = kani::any();
        let trailing_nl: bool = kani::any();
        let before: usize = kani::any();
        if consistent_prior {
            // the summary was in step with updates.jsonl before the wake: before == p
            kani::assume(before == p);
        }

        let mut buf = [0u8; 48];
        let mut n = 0usize;
        let total = p + appended as usize;
        let mut i = 0;
        while i < total {
            buf[n] = b'{';
            buf[n + 1] = b'}';
            n += 2;
            if i + 1 < total || trailing_nl {
                if crlf {
                    buf[n] = b'\r';
                    n += 1;
                }
                buf[n] = b'\n';
                n += 1;
            }
            if blank_mid && i + 1 < total {
                buf[n] = b' ';
                buf[n + 1] = b'\n';
                n += 2;
            }
            i += 1;
        }
        // built from ASCII bytes only
        let text = unsafe { core::str::from_utf8_unchecked(&buf[..n]) };
        assert_eq!(recount_num_messages(Some(text), before), total);
        kani::cover!(total == 4 && crlf && blank_mid && trailing_nl);
        kani::cover!(before != total);
        kani::cover!(before == total);
    }

    #[kani::proof]
    #[kani::unwind(40)]
    fn h2_recount_equals_records_for_any_prior_and_interleaving() {
        wake_abort(false);
    }

    /// H2b: same, with the realistic prior (summary == records before the wake). The only way to
    /// disagree is the wake's own prompt update landing in updates.jsonl: the 3-vs-4 of 3fc11ae59.
    #[kani::proof]
    #[kani::unwind(40)]
    fn h2b_recount_after_a_consistent_prior() {
        wake_abort(true);
    }

    /// H3: the documented fallback. An unreadable updates.jsonl keeps the prior value.
    #[kani::proof]
    fn h3_unreadable_log_keeps_prior() {
        let before: usize = kani::any();
        assert_eq!(recount_num_messages(None, before), before);
    }

    /// H4: any valid UTF-8 up to 4 bytes (non-ASCII whitespace too): no panic, and the count
    /// never exceeds the number of '\n' bytes plus one.
    #[kani::proof]
    #[kani::unwind(6)]
    fn h4_total_on_any_utf8() {
        let buf: [u8; 4] = kani::any();
        if let Ok(text) = core::str::from_utf8(&buf) {
            let nl = buf.iter().filter(|&&b| b == b'\n').count();
            assert!(count_nonempty_lines(text) <= nl + 1);
        }
    }
}

#[cfg(test)]
mod differential {
    use super::wake_count::count_nonempty_lines;

    /// The pre-extraction form (78146120c `count_updates_lines` body).
    fn lines_form(text: &str) -> usize {
        text.lines().filter(|line| !line.trim().is_empty()).count()
    }

    /// Exhaustive over a 9-char alphabet (ASCII, NBSP, EM SPACE, U+0085, CRLF pieces) up to 6 chars.
    #[test]
    fn chars_loop_equals_lines_form_exhaustively() {
        let alpha = [
            'a', ' ', '\t', '\r', '\n', '\u{a0}', '\u{2003}', '\u{85}', 'é',
        ];
        let mut checked = 0u64;
        for len in 0..=6u32 {
            let total = (alpha.len() as u64).pow(len);
            for mut code in 0..total {
                let mut s = String::new();
                for _ in 0..len {
                    s.push(alpha[(code % alpha.len() as u64) as usize]);
                    code /= alpha.len() as u64;
                }
                assert_eq!(count_nonempty_lines(&s), lines_form(&s), "{s:?}");
                checked += 1;
            }
        }
        assert_eq!(checked, 597871);
    }
}

#[cfg(kani)]
mod session_kernel {
    #![forbid(unsafe_code)]

    use xai_grok_session_kernel::{
        chain::{advance_in_band, handover_valid, retract_cursor, sealed_prefix_len},
        compaction::{carry_cut, validate_cut, CompactionError},
        frame::{
            entry_allows_out_of_band, resolve_replay_policy, AttemptId, BranchHeadMoved,
            FrameClass, JournalEntryKind, ParkReason, Payload, ReplayPolicy, SegmentCutRef,
            SignalKey, StepEffect, StepId, StepOutcome, WakeReason,
        },
        step_fold::{
            advance_signal_slot, can_execute_effect, can_settle_parent, can_spawn_child,
            can_start_attempt, check_workflow_seq, has_valid_human_payload, recover_lease_status,
            recover_step_phase, CrashSettlement, LeaseStatus, SignalOp, SignalSlot, StepPhase,
        },
    };

    #[kani::proof]
    #[kani::unwind(18)] // Includes the 16-byte writer UUID comparison.
    fn sealed_chain_fold_kani() {
        let first = u64::from(kani::any::<u8>());
        let end = u64::from(kani::any::<u8>());
        let physical = usize::from(kani::any::<u8>());
        kani::assume(first > 0 && physical <= 6);
        let bound = sealed_prefix_len(first, physical, end);
        if end < first || end >= first + physical as u64 {
            assert!(bound.is_none());
            return;
        }
        let count = bound.unwrap();
        assert!(count > 0 && count <= physical);
        assert_eq!(first + count as u64, end + 1);

        let classes: [bool; 6] = kani::any();
        let prior = u64::from(kani::any::<u8>());
        kani::assume(prior < first && (first == 1 || prior > 0));
        let mut in_band = prior;
        let mut out_of_band = 0;
        for i in 0..count {
            let class = if i > 0 && classes[i] {
                out_of_band += 1;
                FrameClass::OutOfBand
            } else {
                FrameClass::InBand
            };
            in_band = advance_in_band(in_band, class).unwrap();
        }
        assert_eq!(in_band + out_of_band, prior + count as u64);

        let predecessor = if first == 1 { 1 } else { 2 };
        let actual = SegmentCutRef {
            prev_gen: predecessor,
            prev_writer_uuid: kani::any(),
            accepted_through_seq: end,
            accepted_through_in_band_seq: in_band,
            accepted_tail_crc32c: kani::any(),
        };
        let seal = SegmentCutRef {
            prev_gen: kani::any(),
            prev_writer_uuid: kani::any(),
            accepted_through_seq: kani::any(),
            accepted_through_in_band_seq: kani::any(),
            accepted_tail_crc32c: kani::any(),
        };
        let valid = handover_valid(predecessor + 1, end + 1, seal, actual);
        assert_eq!(
            valid,
            seal.prev_gen == predecessor
                && seal.prev_writer_uuid == actual.prev_writer_uuid
                && seal.accepted_through_seq == end
                && seal.accepted_through_in_band_seq == in_band
                && seal.accepted_tail_crc32c == actual.accepted_tail_crc32c
        );
        assert!(!handover_valid(predecessor, end + 1, seal, actual));
        assert!(!handover_valid(predecessor + 1, end, seal, actual));

        let sparse = handover_valid(predecessor + 2, end + 1, seal, actual);
        assert_eq!(sparse, valid);
        let populated = SegmentCutRef {
            prev_gen: predecessor + 1,
            ..actual
        };
        assert!(!handover_valid(predecessor + 2, end + 1, actual, populated));
        kani::cover!(valid && count < physical);
        kani::cover!(sparse && first == 1 && out_of_band > 0 && count + 2 <= physical);
        kani::cover!(sparse && prior > 0 && out_of_band > 0 && count < physical);
        kani::cover!(!valid && seal.accepted_tail_crc32c != actual.accepted_tail_crc32c);
    }

    #[kani::proof]
    fn cursor_retract_kani() {
        let parents = [0, 0, kani::any::<u64>(), kani::any::<u64>()];
        kani::assume(parents[2] < 2 && parents[3] < 3);
        let len = kani::any::<usize>();
        kani::assume(len >= 1 && len <= parents.len());
        let moved = BranchHeadMoved {
            entry_id: kani::any(),
            parent_entry_id: kani::any(),
        };
        let head = retract_cursor(&parents[..len], moved);
        if moved.entry_id < len as u64 && moved.parent_entry_id == parents[moved.entry_id as usize]
        {
            assert_eq!(head, Some(moved.entry_id));
        } else {
            assert!(head.is_none());
        }
        kani::cover!(len == 4 && head == Some(0));
        kani::cover!(len == 4 && head == Some(2) && parents[3] != 2);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn compaction_carry_kani() {
        let pairs: [(u64, u64); 2] = kani::any();
        let candidate: u64 = kani::any();
        kani::assume(candidate > 0 && candidate <= 6);
        for (call, result) in pairs {
            kani::assume(1 <= call && call < result && result <= 6);
        }
        let cut = carry_cut(6, candidate, &pairs).unwrap();
        assert!(candidate <= cut && cut <= 6);
        assert!(validate_cut(6, cut, &pairs).is_ok());
        let recorded = validate_cut(6, candidate, &pairs);
        assert_eq!(recorded.is_ok(), candidate == cut);
        assert_eq!(
            matches!(recorded, Err(CompactionError::SplitPair)),
            candidate < cut
        );
        for i in candidate..=cut {
            let split = (pairs[0].0 <= i && i < pairs[0].1) || (pairs[1].0 <= i && i < pairs[1].1);
            assert_eq!(split, i != cut);
        }
        kani::cover!(candidate == cut);
        kani::cover!(candidate < pairs[0].0 && cut == pairs[0].1 && pairs[1].1 < cut);
    }

    #[kani::proof]
    #[kani::unwind(34)] // Includes the 32-byte Blake3Hash comparison.
    fn step_fold_kani() {
        let tool_safe: bool = kani::any();
        let caller_safe: bool = kani::any();
        let replay = resolve_replay_policy(tool_safe, caller_safe);
        assert_eq!(replay == ReplayPolicy::Safe, tool_safe && caller_safe);

        let max_crash_restarts: u8 = kani::any();
        kani::assume(max_crash_restarts <= 2);

        let detached: bool = kani::any();
        let has_lease: bool = kani::any();

        // Compact 2-step symbolic machine: parent (0) and child (1).
        let mut parent_phase = StepPhase::Intended;
        let mut parent_attempts: u32 = 0;
        let mut parent_effects: u32 = 0;
        let mut parent_last_effect_attempt: u32 = 0;
        let mut parent_restarts: u8 = 0;
        let mut parent_cancel = false;
        let mut parent_lease = if has_lease {
            LeaseStatus::Active
        } else {
            LeaseStatus::None
        };
        let mut child_exists = false;
        let mut child_phase = StepPhase::Intended;
        let mut signal = SignalSlot::None;
        let mut signal_consumes: u8 = 0;
        let mut wf_next_seq: u64 = 0;

        for _ in 0..7 {
            let op: u8 = kani::any();
            kani::assume(op < 11);
            match op {
                0 => {
                    // Start attempt on parent.
                    if can_start_attempt(replay, parent_attempts, parent_phase, parent_cancel) {
                        assert!(!parent_cancel);
                        parent_attempts += 1;
                        parent_phase = StepPhase::Running;
                    }
                }
                10 => {
                    // Execute side effect bound to the current active attempt (R04).
                    if can_execute_effect(parent_phase, parent_attempts, parent_last_effect_attempt)
                    {
                        parent_effects += 1;
                        parent_last_effect_attempt = parent_attempts;
                    }
                }
                1 => {
                    // Checkpoint progress resets consecutive crash restarts.
                    if parent_phase == StepPhase::Running {
                        parent_restarts = 0;
                    }
                }
                2 => {
                    // Park parent (resets crash restarts); HumanInteraction requires non-zero blob.
                    let is_human: bool = kani::any();
                    let idx: usize = kani::any();
                    kani::assume(idx < 32);
                    let byte: u8 = kani::any();
                    let mut blob = [0u8; 32];
                    blob[idx] = byte;
                    let payload_ok = !is_human || has_valid_human_payload(&blob);
                    assert_eq!(has_valid_human_payload(&blob), byte != 0);
                    if parent_phase == StepPhase::Running && payload_ok {
                        parent_phase = StepPhase::Parked;
                        parent_restarts = 0;
                    }
                }
                3 => {
                    // Out-of-band signal delivery.
                    if !matches!(parent_phase, StepPhase::Completing | StepPhase::Settled) {
                        signal = advance_signal_slot(signal, SignalOp::Deliver).unwrap();
                    }
                }
                4 => {
                    // Signal wake consumes buffered signal once.
                    if parent_phase == StepPhase::Parked {
                        if let Ok(next) = advance_signal_slot(signal, SignalOp::Consume) {
                            signal = next;
                            signal_consumes += 1;
                            parent_phase = StepPhase::Running;
                        }
                    }
                }
                5 => {
                    // Out-of-band cancel request on parent; drains if live non-detached child exists.
                    if parent_phase != StepPhase::Settled {
                        parent_cancel = true;
                        let live_child =
                            child_exists && !detached && child_phase != StepPhase::Settled;
                        if live_child {
                            parent_phase = StepPhase::Completing;
                        }
                    }
                }
                6 => {
                    // Spawn child under parent (first-writer-wins + parent state guard).
                    if !child_exists && can_spawn_child(parent_phase, parent_cancel) {
                        assert!(!parent_cancel);
                        assert!(!matches!(
                            parent_phase,
                            StepPhase::Completing | StepPhase::Settled
                        ));
                        child_exists = true;
                        child_phase = StepPhase::Running;
                    }
                }
                7 => {
                    // Settle child.
                    if child_exists {
                        child_phase = StepPhase::Settled;
                    }
                }
                8 => {
                    // Settle or drain parent.
                    let live_child = child_exists && !detached && child_phase != StepPhase::Settled;
                    if parent_phase != StepPhase::Settled {
                        if can_settle_parent(live_child) {
                            assert!(!live_child);
                            parent_phase = StepPhase::Settled;
                            if parent_lease == LeaseStatus::Active {
                                parent_lease = LeaseStatus::Released;
                            }
                        } else {
                            parent_phase = StepPhase::Completing;
                        }
                    }
                }
                _ => {
                    // Process crash and successor recovery.
                    let was_parked = parent_phase == StepPhase::Parked;
                    let was_running = parent_phase == StepPhase::Running;
                    let was_active_lease = parent_lease == LeaseStatus::Active;
                    let child_live = child_exists && !detached && child_phase != StepPhase::Settled;
                    let decision = recover_step_phase(
                        parent_phase,
                        replay,
                        parent_restarts,
                        max_crash_restarts,
                        child_live,
                        parent_cancel,
                    );
                    if was_parked {
                        assert_eq!(decision.next_phase, StepPhase::Parked);
                        assert_eq!(decision.next_crash_restarts, parent_restarts);
                        assert_eq!(decision.settlement, CrashSettlement::None);
                    }
                    if was_running && parent_cancel {
                        assert_ne!(decision.next_phase, StepPhase::Intended);
                        assert_eq!(decision.settlement, CrashSettlement::Cancelled);
                    }
                    parent_lease =
                        recover_lease_status(parent_lease, was_running && decision.charge_lease);
                    if was_running && was_active_lease {
                        assert_eq!(parent_lease, LeaseStatus::Charged);
                    }
                    parent_phase = decision.next_phase;
                    parent_restarts = decision.next_crash_restarts;
                }
            }

            // Global step_fold invariants checked after every symbolic transition.
            if replay == ReplayPolicy::Never {
                assert!(parent_attempts <= 1);
            }
            assert!(parent_effects <= parent_attempts);
            assert!(parent_last_effect_attempt <= parent_attempts);
            assert!(parent_restarts <= max_crash_restarts);
            assert!(signal_consumes <= 1);
            if parent_phase == StepPhase::Settled {
                assert_ne!(parent_lease, LeaseStatus::Active);
                assert!(!(child_exists && !detached && child_phase != StepPhase::Settled));
            }
            if child_exists && parent_cancel {
                assert!(!can_spawn_child(parent_phase, parent_cancel));
            }
        }

        // Verify workflow dense 0-based seq check and closed OutOfBand driver fence.
        let candidate_seq: u64 = kani::any();
        assert_eq!(check_workflow_seq(wf_next_seq, candidate_seq), candidate_seq == 0);
        wf_next_seq += 1;
        assert!(check_workflow_seq(wf_next_seq, 1));
        assert!(!check_workflow_seq(wf_next_seq, 0));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::TurnCommitted));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::TurnClosed));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::StepIntended {
            step_id: StepId(String::new()),
            turn_id: 1,
            parent_step_id: None,
            detached: false,
            effect: StepEffect::CompactionJob {
                compaction_id: String::new(),
            },
            replay: ReplayPolicy::Never,
            budget_lease: None,
            args: Payload::Inline(Vec::new()),
        }));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::StepAttemptStarted {
            step_id: StepId(String::new()),
            attempt_id: AttemptId(1),
            attempt_no: 1,
        }));
        assert!(!entry_allows_out_of_band(
            &JournalEntryKind::StepProgressCheckpointed {
                step_id: StepId(String::new()),
                attempt_id: AttemptId(1),
                checkpoint_blob: [0; 32],
            }
        ));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::StepOutputRecorded {
            step_id: StepId(String::new()),
            ordinal: 0,
            output: Payload::Inline(Vec::new()),
        }));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::StepParked {
            step_id: StepId(String::new()),
            reason: ParkReason::Timer,
            wake_at_ms: None,
            signal_keys: Vec::new(),
            checkpoint_blob: None,
        }));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::StepResumed {
            step_id: StepId(String::new()),
            wake: WakeReason::TimerElapsed,
        }));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::StepDraining {
            step_id: StepId(String::new()),
            pending_outcome: StepOutcome::Cancelled,
        }));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::StepSettled {
            step_id: StepId(String::new()),
            outcome: StepOutcome::Cancelled,
        }));
        assert!(!entry_allows_out_of_band(&JournalEntryKind::StateDocUpdated {
            doc_key: String::new(),
            revision: 1,
            payload: Payload::Inline(Vec::new()),
        }));
        assert!(entry_allows_out_of_band(&JournalEntryKind::SignalDelivered {
            target_step_id: StepId(String::new()),
            key: SignalKey(String::new()),
            delivery_id: String::new(),
            payload: None,
        }));
        assert!(entry_allows_out_of_band(
            &JournalEntryKind::StepCancelRequested {
                step_id: StepId(String::new()),
                reason: String::new(),
            }
        ));

        // Exhaustively verify can_start_attempt never allows a 2nd attempt on Never,
        // and consumed signals never re-buffer on re-delivery.
        let any_attempts: u32 = kani::any();
        kani::assume(any_attempts >= 1);
        assert!(!can_start_attempt(
            ReplayPolicy::Never,
            any_attempts,
            StepPhase::Intended,
            false
        ));
        assert!(!can_start_attempt(
            ReplayPolicy::Safe,
            0,
            StepPhase::Intended,
            true
        ));
        assert!(!can_execute_effect(StepPhase::Running, 2, 2));
        assert_eq!(
            advance_signal_slot(SignalSlot::Consumed, SignalOp::Deliver),
            Ok(SignalSlot::Consumed)
        );

        kani::cover!(replay == ReplayPolicy::Safe && parent_restarts == max_crash_restarts && max_crash_restarts == 2);
        kani::cover!(signal_consumes == 1 && signal == SignalSlot::Consumed);
        kani::cover!(parent_lease == LeaseStatus::Charged);
        kani::cover!(child_exists && !detached && parent_phase == StepPhase::Completing);
        kani::cover!(parent_phase == StepPhase::Parked);
    }
}
