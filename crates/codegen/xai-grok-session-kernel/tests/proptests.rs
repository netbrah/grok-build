mod support;

use std::collections::BTreeSet;

use proptest::prelude::*;
use support::{native, route};
use xai_grok_session_kernel::{
    Wire,
    affinity::{
        CanonicalBlock, NativeKind, ReplayOverlay, RetryContext, RetryTerminal,
        SKIP_THOUGHT_SIGNATURE_VALIDATOR, begin_retry, project,
    },
    frame::{
        AttemptId, BudgetLease, Frame, FrameClass, FrameError, INLINE_LIMIT, JournalEntryKind,
        LeaseAcquired, ParkReason, Payload, PendingKind, ReplayPolicy, SignalKey, StepEffect,
        StepId, StepOutcome, TurnBinding, TxBatch, WakeReason, resolve_replay_policy,
        workflow_root_lane_key,
    },
    pairing::{
        CompletedPair, DeferredToolsLoaded, FileEditToolProfile, PatchMode, ToolCallIdFormat,
        project_pairs,
    },
    step_fold::{LeaseStatus, StepFoldError, StepFoldState, StepPhase, apply_step_frame},
};

proptest! {
    #[test]
    fn frame_roundtrip_proptest(
        generation in 1..=u64::MAX,
        seq in 1..=u64::MAX,
        data in prop_oneof![
            8 => prop::collection::vec(any::<u8>(), 0..1024),
            1 => (any::<u8>(), INLINE_LIMIT - 1..=INLINE_LIMIT + 1).prop_map(|(byte, len)| vec![byte; len]),
        ],
        cut in any::<usize>(),
    ) {
        let payload = Payload::new(&data);
        match &payload {
            Payload::Inline(bytes) => {
                prop_assert!(data.len() <= INLINE_LIMIT);
                prop_assert_eq!(bytes, &data);
            }
            Payload::Cas(blob) => {
                prop_assert!(data.len() > INLINE_LIMIT);
                prop_assert_eq!(blob.len, data.len() as u64);
                prop_assert_eq!(&blob.blake3, &blake3::hash(&data).to_hex().to_string());
            }
        }
        let binding = TurnBinding {model: "base".into(), effort: "high".into()};
        let batch = TxBatch::new(1, 0, binding, vec![payload]);
        let frame = Frame::new(generation, seq, JournalEntryKind::TxBatch(batch)).unwrap();
        let line = frame.encode();
        let decoded = Frame::decode(line).unwrap();
        prop_assert_eq!(&decoded, &frame);
        prop_assert_eq!(decoded.encode(), line);
        prop_assert_eq!(Frame::decode(&line[..cut % line.len()]), Err(FrameError::TornTail));
        let mut corrupt = line.to_vec();
        let json_start = line.iter().position(|&b| b == b'{').unwrap();
        let i = json_start + cut % (line.len() - json_start - 1);
        corrupt[i] ^= 1;
        prop_assert_eq!(Frame::decode(&corrupt), Err(FrameError::ChecksumMismatch));
    }

    #[test]
    fn strip_on_retry_proptest(
        model in "[a-z0-9_-]{1,20}",
        hashes in prop::collection::btree_set("[a-f0-9]{8,32}", 2..9),
        selected in any::<usize>(),
        failure in prop_oneof![100u16..200, 201u16..600],
    ) {
        let target = route(Wire::GenerateContent, &model);
        let hashes: Vec<_> = hashes.into_iter().collect();
        let index = selected % hashes.len();
        let rejected = &hashes[index];
        let history: Vec<_> = hashes.iter().flat_map(|hash| [
            CanonicalBlock::GeminiSkip,
            native(&target, hash, NativeKind::GeminiThought),
        ]).collect();
        let original = serde_json::to_vec(&history).unwrap();
        let overlay = ReplayOverlay::default();
        let baseline = project(&history, &target, &[], &overlay);
        let mut stripped = baseline.clone();
        stripped[2 * index + 1].native = None;
        let context = RetryContext {attempt_id: selected as u64, head: history.len() as u64, binding: &target};
        for (http, terminal) in [
            (failure, RetryTerminal::Failed),
            (200, RetryTerminal::Failed),
            (200, RetryTerminal::UnexpectedEof),
            (200, RetryTerminal::Cancelled),
            (200, RetryTerminal::Completed),
        ] {
            let retry = begin_retry(&history, context, &[], &overlay, rejected, 400).unwrap();
            prop_assert_eq!(&retry.projected, &stripped);
            for skip in retry.projected.iter().step_by(2) {
                prop_assert_eq!(skip.text.as_str(), SKIP_THOUGHT_SIGNATURE_VALIDATOR);
            }
            let mut current = overlay.clone();
            let outcome = retry.finish(context, http, terminal, &mut current);
            prop_assert_eq!(outcome.login, http == 401);
            let accepted = terminal == RetryTerminal::Completed;
            prop_assert_eq!(outcome.accepted, accepted);
            prop_assert_eq!(current.committed().len(), usize::from(accepted));
            let replay = project(&history, &target, &[], &current);
            prop_assert_eq!(&replay, if accepted { &stripped } else { &baseline });
            for skip in replay.iter().step_by(2) {
                prop_assert_eq!(skip.text.as_str(), SKIP_THOUGHT_SIGNATURE_VALIDATOR);
                prop_assert!(skip.native.is_none());
            }
            prop_assert_eq!(serde_json::to_vec(&history).unwrap(), &original[..]);
            prop_assert!(overlay.committed().is_empty());
        }
    }

    #[test]
    fn tool_pairing_and_id_norm_proptest(
        inputs in prop::collection::vec(
            (prop_oneof!["[A-Za-z0-9_-]{0,62}", "[^|]{1,96}", "[a-z]{64,450}"], any::<bool>()),
            1..9,
        ),
    ) {
        let mut history: Vec<_> = inputs.iter().enumerate().map(|(i, (stem, error))| {
            let (source, name) = if i % 2 == 0 {
                (FileEditToolProfile::ApplyPatch, "apply_patch")
            } else {
                (FileEditToolProfile::CreateEdit, "Edit")
            };
            let id = format!("{i}-{stem}");
            let mut pair = CompletedPair::new(i as u64, ToolCallIdFormat::ResponsesComposite, source, name, format!("{id}|item"), format!("{id}|other"));
            pair.is_error = *error;
            pair.images.push("photo".into());
            pair
        }).collect();
        let loaded = DeferredToolsLoaded::default();
        let edit = |instance, id: &str| CompletedPair::new(
            instance, ToolCallIdFormat::ResponsesComposite, FileEditToolProfile::CreateEdit,
            "Edit", format!("{id}|i"), format!("{id}|j")
        );
        history.extend([edit(10, "a.b"), edit(11, "a_b")]);
        for (wire, cap) in [
            (Wire::Chat, 40),
            (Wire::Messages, 64),
            (Wire::GenerateContent, 64),
            (Wire::Interactions, 64),
        ] {
            let pairs = project_pairs(&history, wire, &loaded, PatchMode::Freeform).unwrap();
            let mut extended = history.clone();
            // The new legal ID is exactly the alias allocated to a.b.
            let alias = &pairs.pairs[inputs.len()].call_id;
            extended.extend([
                edit(12, alias), edit(13, &"x".repeat(cap)), edit(14, &"x".repeat(cap + 1)),
                edit(15, "a.b"), edit(16, "a_b"),
                CompletedPair::new(17, ToolCallIdFormat::Opaque, FileEditToolProfile::CreateEdit,
                    "Edit", "a_b|i", "a_b|i"),
            ]);
            let full = project_pairs(&extended, wire, &loaded, PatchMode::Freeform).unwrap();
            prop_assert_eq!(&full.pairs[..history.len()], &pairs.pairs[..]);
            prop_assert_eq!(full.pairs.len(), extended.len());
            prop_assert_eq!(&full.pairs[inputs.len() + 1].call_id, "a_b");
            prop_assert_eq!(&full.pairs[history.len() + 1].call_id, &"x".repeat(cap));
            let mut used = BTreeSet::new();
            let mut restored = Vec::new();
            for (pair, item) in full.pairs.iter().zip(&extended) {
                prop_assert_eq!(&pair.name, &item.name);
                prop_assert_eq!(pair.call_instance, item.call_instance);
                prop_assert_eq!(&pair.call_id, &pair.result_id);
                prop_assert!(used.insert(&pair.call_id));
                prop_assert!((1..=cap).contains(&pair.call_id.len()));
                prop_assert!(pair.call_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
                if wire == Wire::Messages {
                    prop_assert_eq!(pair.result_images.is_empty(), item.is_error || item.images.is_empty());
                    prop_assert_eq!(!pair.user_images.is_empty(), item.is_error && !item.images.is_empty());
                }
                let original = full.original(&pair.result_id).unwrap();
                prop_assert_eq!(original, item);
                restored.push(original.clone());
            }
            let again = project_pairs(&restored, wire, &loaded, PatchMode::Freeform).unwrap();
            prop_assert_eq!(again, full);
        }
        let responses = project_pairs(&history, Wire::Responses, &loaded, PatchMode::Freeform).unwrap();
        for (pair, item) in responses.pairs.iter().zip(&history) {
            let stem = item.call_id.split_once('|').unwrap().0;
            prop_assert_eq!(pair.call_id.as_str(), stem);
            prop_assert_eq!(pair.result_id.as_str(), stem);
        }
    }

    #[test]
    fn projection_affinity_proptest(
        changed in 0..=10u8,
        watermark in 1..=u32::MAX,
        earlier in any::<u32>(),
        suffix in ".*",
    ) {
        for (wire, kind) in [
            (Wire::Messages, NativeKind::AnthropicThinking { prefix_binding: watermark.into() }),
            (Wire::GenerateContent, NativeKind::GeminiThought),
            (Wire::Interactions, NativeKind::GeminiThought),
            (Wire::Responses, NativeKind::EncryptedContent),
        ] {
            let source = route(wire, "base");
            let mut target = source.clone();
            match changed {
                0 => target.provider_id = "other".into(),
                1 => target.wire = Wire::Chat,
                2 => target.endpoint_origin = "alternate".into(),
                3 => target.wire_model_id = "sibling".into(),
                4 => target.account_scope = "other".into(),
                5 => target.enc_affinity_pin = "other".into(),
                6 => target.responses_framing = "lite".into(),
                7 => target.thinking_enabled = false,
                8 => { target.replay_affecting_betas.insert("beta".into()); }
                _ => {}
            }
            let mut history = vec![
                CanonicalBlock::ApiRefusal("refusal".into()),
                native(&source, "sig", kind),
                CanonicalBlock::SyntheticError("refusal prose".into()),
            ];
            let overlay = ReplayOverlay::default();
            let edits = [u64::from(earlier), u64::MAX, u64::MAX];
            let prefix = project(&history, &target, &edits, &overlay);
            let visible = match wire {
                Wire::Messages => (changed >= 9 || changed == 3) && earlier <= watermark,
                _ => changed >= 9,
            };
            prop_assert_eq!(prefix.len(), 2);
            prop_assert_eq!(prefix[0].native.as_deref(), visible.then_some("sig"));
            prop_assert_eq!(prefix[1].text.as_str(), "error");
            history.push(CanonicalBlock::Text(suffix.clone()));
            let extended = project(&history, &target, &edits, &overlay);
            prop_assert_eq!(&extended[..prefix.len()], &prefix[..]);
        }
    }

    #[test]
    fn step_fold_invariants_proptest(
        tool_safe in any::<bool>(),
        caller_safe in any::<bool>(),
        has_lease in any::<bool>(),
        detached_child in any::<bool>(),
        max_crash_restarts in 0u8..=3u8,
        ops in prop::collection::vec(0u8..12u8, 1..24),
    ) {
        let mut state = StepFoldState::default();
        let mut generation = 1u64;
        let mut seq = 1u64;
        let mut next_seq = || {
            let s = seq;
            seq += 1;
            s
        };
        let lease = Frame::new(
            generation,
            next_seq(),
            JournalEntryKind::LeaseAcquired(LeaseAcquired {
                writer_uuid: [1; 16],
                prev_cut: None,
            }),
        )
        .unwrap();
        apply_step_frame(&mut state, &lease, max_crash_restarts).unwrap();

        let replay = resolve_replay_policy(tool_safe, caller_safe);
        prop_assert_eq!(replay == ReplayPolicy::Safe, tool_safe && caller_safe);

        let root_key = workflow_root_lane_key("wf-prop");
        let req0 = *blake3::hash(b"prop-req-0").as_bytes();
        let parent_intend = Frame::new(
            generation,
            next_seq(),
            JournalEntryKind::StepIntended {
                step_id: StepId::from("p"),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::workflow_host_call(
                    "wf-prop".into(),
                    root_key,
                    0,
                    "ask".into(),
                    req0,
                ),
                replay,
                budget_lease: has_lease.then(|| BudgetLease {
                    lease_id: "l-prop".into(),
                    agent_spawn_grant: 1,
                }),
                args: Payload::new(b"{}"),
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &parent_intend, max_crash_restarts).unwrap();

        let mut first_parent_outcome: Option<StepOutcome> = None;
        let mut signal_consumes = 0u32;
        let mut doc_rev = 0u64;

        for op in ops {
            let p_id = StepId::from("p");
            let c_id = StepId::from("c");
            let p_phase = state.steps[&p_id].phase;
            let p_attempts = state.steps[&p_id].attempts;
            match op {
                0 => {
                    // Attempt start on parent.
                    let attempt_no = p_attempts + 1;
                    let f = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::StepAttemptStarted {
                            step_id: p_id.clone(),
                            attempt_id: AttemptId(u64::from(attempt_no)),
                            attempt_no,
                        },
                    )
                    .unwrap();
                    let res = apply_step_frame(&mut state, &f, max_crash_restarts);
                    if replay == ReplayPolicy::Never && p_attempts >= 1 {
                        prop_assert!(res.is_err());
                    }
                }
                1 => {
                    // Checkpoint progress on parent.
                    if let Some(aid) = state.steps[&p_id].active_attempt {
                        let f = Frame::new(
                            generation,
                            next_seq(),
                            JournalEntryKind::StepProgressCheckpointed {
                                step_id: p_id.clone(),
                                attempt_id: aid,
                                checkpoint_blob: [9; 32],
                            },
                        )
                        .unwrap();
                        if apply_step_frame(&mut state, &f, max_crash_restarts).is_ok() {
                            prop_assert_eq!(state.steps[&p_id].crash_restarts, 0);
                        }
                    }
                }
                2 => {
                    // Park parent on HumanInteraction (valid digest).
                    let f = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::StepParked {
                            step_id: p_id.clone(),
                            reason: ParkReason::HumanInteraction {
                                kind: PendingKind::Permission,
                                interaction_id: "i".into(),
                                call_id: "c".into(),
                                hook_name: None,
                                prompt_payload_blob: *blake3::hash(b"ok").as_bytes(),
                            },
                            wake_at_ms: None,
                            signal_keys: vec![SignalKey::from("k1")],
                            checkpoint_blob: None,
                        },
                    )
                    .unwrap();
                    let _ = apply_step_frame(&mut state, &f, max_crash_restarts);
                }
                3 => {
                    // Deliver signal out-of-band.
                    let s = next_seq();
                    let f = Frame::with_class(
                        generation,
                        s,
                        FrameClass::OutOfBand,
                        JournalEntryKind::SignalDelivered {
                            target_step_id: p_id.clone(),
                            key: SignalKey::from("k1"),
                            delivery_id: format!("d-{s}"),
                            payload: None,
                        },
                    )
                    .unwrap();
                    let _ = apply_step_frame(&mut state, &f, max_crash_restarts);
                }
                4 => {
                    // Resume parent with signal.
                    let f = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::StepResumed {
                            step_id: p_id.clone(),
                            wake: WakeReason::Signal {
                                key: SignalKey::from("k1"),
                                delivery_id: "d".into(),
                            },
                        },
                    )
                    .unwrap();
                    if apply_step_frame(&mut state, &f, max_crash_restarts).is_ok() {
                        signal_consumes += 1;
                    }
                }
                5 => {
                    // Spawn child under parent.
                    let f = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::StepIntended {
                            step_id: c_id.clone(),
                            turn_id: 1,
                            parent_step_id: Some(p_id.clone()),
                            detached: detached_child,
                            effect: StepEffect::HostTool {
                                call_id: "cc".into(),
                                tool_name: "sub".into(),
                            },
                            replay: ReplayPolicy::Never,
                            budget_lease: None,
                            args: Payload::new(b"{}"),
                        },
                    )
                    .unwrap();
                    let res = apply_step_frame(&mut state, &f, max_crash_restarts);
                    if matches!(p_phase, StepPhase::Completing | StepPhase::Settled)
                        || state.steps[&p_id].cancel_requested
                    {
                        prop_assert!(matches!(
                            res,
                            Err(StepFoldError::ParentDrainingOrSettled | StepFoldError::DuplicateStepId)
                        ));
                    }
                }
                6 => {
                    // Cancel parent out-of-band.
                    let f = Frame::with_class(
                        generation,
                        next_seq(),
                        FrameClass::OutOfBand,
                        JournalEntryKind::StepCancelRequested {
                            step_id: p_id.clone(),
                            reason: "stop".into(),
                        },
                    )
                    .unwrap();
                    let _ = apply_step_frame(&mut state, &f, max_crash_restarts);
                }
                7 => {
                    // Settle child if present.
                    if state.steps.contains_key(&c_id) {
                        let f = Frame::new(
                            generation,
                            next_seq(),
                            JournalEntryKind::StepSettled {
                                step_id: c_id.clone(),
                                outcome: StepOutcome::Succeeded { result: None },
                            },
                        )
                        .unwrap();
                        let _ = apply_step_frame(&mut state, &f, max_crash_restarts);
                    }
                }
                8 => {
                    // Attempt to settle parent.
                    let live_child = state.has_live_non_detached_children(&p_id);
                    let f = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::StepSettled {
                            step_id: p_id.clone(),
                            outcome: StepOutcome::Succeeded { result: None },
                        },
                    )
                    .unwrap();
                    let res = apply_step_frame(&mut state, &f, max_crash_restarts);
                    if live_child && p_phase != StepPhase::Settled {
                        prop_assert_eq!(res, Err(StepFoldError::UnsettledChildren));
                    }
                }
                9 => {
                    // Crash and recover to next generation.
                    let was_parked = state.steps[&p_id].phase == StepPhase::Parked;
                    let was_running_leased = state.steps[&p_id].phase == StepPhase::Running
                        && state.steps[&p_id].lease_status == LeaseStatus::Active;
                    generation += 1;
                    let f = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::LeaseAcquired(LeaseAcquired {
                            writer_uuid: [generation as u8; 16],
                            prev_cut: None,
                        }),
                    )
                    .unwrap();
                    apply_step_frame(&mut state, &f, max_crash_restarts).unwrap();
                    if was_parked {
                        prop_assert_eq!(state.steps[&p_id].phase, StepPhase::Parked);
                    }
                    if was_running_leased {
                        prop_assert_eq!(state.steps[&p_id].lease_status, LeaseStatus::Charged);
                    }
                }
                10 => {
                    // Monotonic StateDocUpdated.
                    doc_rev += 1;
                    let f = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::StateDocUpdated {
                            doc_key: "plan".into(),
                            revision: doc_rev,
                            payload: Payload::new(b"v"),
                        },
                    )
                    .unwrap();
                    apply_step_frame(&mut state, &f, max_crash_restarts).unwrap();
                    let bad = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::StateDocUpdated {
                            doc_key: "plan".into(),
                            revision: doc_rev,
                            payload: Payload::new(b"dup"),
                        },
                    )
                    .unwrap();
                    prop_assert_eq!(
                        apply_step_frame(&mut state, &bad, max_crash_restarts),
                        Err(StepFoldError::StateDocRevisionRegression)
                    );
                }
                _ => {
                    // HumanInteraction park with zero blob is always rejected.
                    let bad = Frame::new(
                        generation,
                        next_seq(),
                        JournalEntryKind::StepParked {
                            step_id: p_id.clone(),
                            reason: ParkReason::HumanInteraction {
                                kind: PendingKind::Question,
                                interaction_id: "i".into(),
                                call_id: "c".into(),
                                hook_name: None,
                                prompt_payload_blob: [0; 32],
                            },
                            wake_at_ms: None,
                            signal_keys: Vec::new(),
                            checkpoint_blob: None,
                        },
                    )
                    .unwrap();
                    prop_assert_eq!(
                        apply_step_frame(&mut state, &bad, max_crash_restarts),
                        Err(StepFoldError::MissingHumanInteractionPayload)
                    );
                }
            }

            // Global invariants after every step.
            let p = &state.steps[&p_id];
            if replay == ReplayPolicy::Never {
                prop_assert!(p.attempts <= 1);
            }
            prop_assert!(p.crash_restarts <= max_crash_restarts);
            prop_assert!(signal_consumes <= 1);
            if p.phase == StepPhase::Settled {
                prop_assert_ne!(p.lease_status, LeaseStatus::Active);
                prop_assert!(!state.has_live_non_detached_children(&p_id));
                match &first_parent_outcome {
                    None => first_parent_outcome = p.outcome.clone(),
                    Some(prev) => prop_assert_eq!(p.outcome.as_ref(), Some(prev)),
                }
            }
        }
    }
}
