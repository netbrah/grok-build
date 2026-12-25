mod support;

use std::{fs, path::Path, process::Command};

use crc::{CRC_32_ISCSI, Crc};
use serde_json::{Value, json};
use support::{native, route};
use xai_grok_session_kernel::{
    Wire,
    affinity::{
        self, NativeKind, ReplayAffinity, ReplayOverlay, RetryContext, RetryTerminal, begin_retry,
    },
    chain::fold,
    compaction::{self, Attempt, CompactionCommitted, Response, Snapshot, carry_cut},
    frame::{
        BranchHeadMoved, CallRef, CasBlobRef, FactKind, Frame, FrameClass,
        JournalEntryKind as Entry, LeaseAcquired, Operation, OperationFact, Payload, ToolCall,
        ToolResult, TurnBinding, TxBatch, decode_segment,
    },
    pairing::{
        CompletedPair, DeferredToolsLoaded, FileEditToolProfile, PatchMode, ToolCallIdFormat,
        ToolCallIdNormalizer, project_pairs,
    },
};

fn check_trace(model: &str, events: &[Value], violation: Option<&str>) {
    let path =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{model}-{}.json", std::process::id()));
    let trace = json!({ "model": model, "events": events });
    fs::write(&path, serde_json::to_vec(&trace).unwrap()).unwrap();
    let output = Command::new("python3")
        .args(["-B", "../../../formal/session-v2/checker/check_trace.py"])
        .arg(&path)
        .output()
        .expect("run the DIN-73 trace checker");
    fs::remove_file(path).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(i32::from(violation.is_some())),
        "{stderr}\n{trace}"
    );
    if let Some(name) = violation {
        assert!(
            stderr
                .trim_end()
                .ends_with(&format!("expected -, got {name}")),
            "{stderr}"
        );
    } else {
        assert_eq!(output.stdout, b"PASS 1 traces\n");
    }
}

fn triple(frame: &Frame) -> Value {
    json!([frame.generation(), frame.seq(), frame.crc32c()])
}

fn writer(uuid: [u8; 16]) -> String {
    format!("{:032x}", u128::from_be_bytes(uuid))
}

fn turn(entry_id: u64, model: &str, effort: &str, ordinals: &[u64]) -> Entry {
    let binding = TurnBinding {
        model: model.into(),
        effort: effort.into(),
    };
    let mut batch = TxBatch::new(entry_id, 0, binding, vec![]);
    batch.calls = ordinals
        .iter()
        .map(|&ordinal| ToolCall {
            ordinal,
            input: Payload::new(b"request"),
        })
        .collect();
    batch.loads.names.push(format!("tool{entry_id}"));
    let target = route(Wire::Responses, model);
    let hash = format!("mask{entry_id}");
    let blocks = [native(&target, &hash, NativeKind::Opaque)];
    let context = RetryContext {
        attempt_id: entry_id,
        head: entry_id,
        binding: &target,
    };
    let retry = begin_retry(&blocks, context, &[], &batch.overlays, &hash, 400).unwrap();
    assert!(
        retry
            .finish(context, 200, RetryTerminal::Completed, &mut batch.overlays)
            .accepted
    );
    Entry::TxBatch(batch)
}

fn frame_body(entry: &Entry) -> Value {
    match entry {
        Entry::TxBatch(batch) => json!({"kind":"TxBatch",
            "entry_id":batch.entry_id, "parent_entry_id":batch.parent_entry_id,
            "model":batch.binding.model, "effort":batch.binding.effort,
            "ordinals":batch.calls.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
            "loads":batch.loads.names,
            "overlays":batch.overlays.committed().iter().map(|r| &r.block_hash).collect::<Vec<_>>() }),
        Entry::ToolResult(result) => json!({"kind":"ToolResult", "entry":result.call.entry_id,
            "ordinal":result.call.ordinal, "interrupted":result.interrupted}),
        Entry::BranchHeadMoved(moved) => {
            json!({"kind":"BranchHeadMoved","leaf_entry_id":moved.entry_id})
        }
        _ => json!(entry),
    }
}

fn view(frames: &[Frame]) -> Value {
    let branch = fold(frames).unwrap().active_branch();
    let bindings: Vec<_> = branch
        .entries
        .iter()
        .map(|e| json!([e.entry_id, e.binding.model, e.binding.effort]))
        .collect();
    let loads: Vec<_> = branch
        .loads
        .iter()
        .flat_map(|(id, tools)| tools.names.iter().map(move |name| json!([id, name])))
        .collect();
    let overlays: Vec<_> = branch
        .overlays
        .iter()
        .flat_map(|(id, overlay)| {
            overlay
                .committed()
                .iter()
                .map(move |r| json!([id, r.block_hash]))
        })
        .collect();
    let results: Vec<_> = branch
        .results
        .iter()
        .map(|r| [r.call.entry_id, r.call.ordinal])
        .collect();
    json!({"op":"view", "bindings":bindings, "loads":loads, "overlays":overlays, "results":results})
}

fn journal_frames() -> Vec<Frame> {
    let acquire = |generation: u8, disk: &[Frame]| {
        let journal = fold(disk).unwrap();
        let header = LeaseAcquired {
            writer_uuid: [generation; 16],
            prev_cut: journal.tail,
        };
        Frame::new(
            generation.into(),
            journal.frames.len() as u64 + 1,
            Entry::LeaseAcquired(header),
        )
        .unwrap()
    };
    let result = |entry_id, ordinal, interrupted| {
        Entry::ToolResult(ToolResult {
            call: CallRef { entry_id, ordinal },
            interrupted,
            output: Payload::new(b"result"),
        })
    };
    let mut disk = vec![
        acquire(1, &[]),
        Frame::with_operation(
            1,
            2,
            turn(1, "m1", "high", &[0, 1]),
            Operation::V1 {
                operation_id: "first-response".into(),
                facts: [
                    FactKind::ChatAppend,
                    FactKind::ChatSnapshot,
                    FactKind::UpdatesSnapshot,
                    FactKind::RewindPoint,
                    FactKind::Announcement,
                    FactKind::Btw,
                    FactKind::Event,
                    FactKind::Checkpoint([1; 16]),
                ]
                .into_iter()
                .map(|kind| OperationFact {
                    kind,
                    payload: Payload::new(b"opaque"),
                })
                .collect(),
            },
        )
        .unwrap(),
        Frame::with_class(1, 3, FrameClass::OutOfBand, Entry::SignalDelivered).unwrap(),
    ];
    let torn = acquire(2, &disk);
    disk.extend(decode_segment(2, torn.encode().strip_suffix(b"\n").unwrap()).unwrap());
    disk.push(acquire(3, &disk));
    disk.push(Frame::new(3, 5, result(1, 1, true)).unwrap());
    disk.push(acquire(4, &disk));
    disk.push(Frame::new(4, 7, result(1, 0, true)).unwrap());
    disk.push(
        Frame::new(
            4,
            8,
            Entry::BranchHeadMoved(BranchHeadMoved {
                entry_id: 0,
                parent_entry_id: 0,
            }),
        )
        .unwrap(),
    );
    disk.push(Frame::new(4, 9, turn(2, "m2", "low", &[0])).unwrap());
    disk.push(Frame::new(4, 10, result(2, 0, false)).unwrap());
    disk.push(Frame::with_class(4, 11, FrameClass::OutOfBand, Entry::StepCancelRequested).unwrap());
    disk.push(acquire(5, &disk));
    disk.push(acquire(6, &disk));
    disk.push(Frame::new(1, 4, turn(2, "late", "low", &[0])).unwrap());
    disk.push(Frame::with_class(1, 5, FrameClass::OutOfBand, Entry::SignalDelivered).unwrap());
    disk
}

#[test]
fn journal_atomicity() {
    let mut events = Vec::new();
    let mut frames = Vec::new();
    for record in journal_frames() {
        let bytes = record.encode();
        let crc = u32::from_str_radix(std::str::from_utf8(&bytes[12..20]).unwrap(), 16).unwrap();
        let computed = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&bytes[21..bytes.len() - 1]);
        let frame = Frame::decode(bytes).unwrap();
        let generation = frame.generation();
        let uuid = writer([generation as u8; 16]);
        if let Entry::LeaseAcquired(header) = frame.entry() {
            if generation > 1 {
                events.push(json!({"op":"crash","gen":generation - 1,"fenced":true}));
            }
            events.push(json!({"op":"reserve","gen":generation,"writer_uuid":uuid}));
            let cut = header.prev_cut.map(|seal| {
                let mut fields = json!(seal);
                fields["prev_writer_uuid"] = json!(writer(seal.prev_writer_uuid));
                fields
            });
            events.push(
                json!({"op":"lease","gen":generation,"writer_uuid":writer(header.writer_uuid),
                "crc":crc, "computed_crc":computed,"cut":cut}),
            );
            if generation == 3 {
                for (field, bad) in [
                    ("prev_writer_uuid", json!("wrong")),
                    ("accepted_through_in_band_seq", json!(3)),
                ] {
                    let mut corrupt = events.clone();
                    corrupt.last_mut().unwrap()["cut"][field] = bad;
                    check_trace("JournalAtomicity", &corrupt, Some("DamagedSealRejected"));
                }
            }
        } else {
            events.push(json!({"op":"frame","gen":generation,"writer_uuid":uuid,
                "seq":frame.seq(),"crc":crc,"computed_crc":computed,
                "out_of_band":frame.class() == FrameClass::OutOfBand,"body":frame_body(frame.entry())}));
        }
        frames.push(frame);
        match record.seq() {
            3 => {
                events.push(json!({"op":"crash","gen":1,"fenced":true}));
                events.push(json!({"op":"reserve","gen":2,"writer_uuid":writer([2;16])}));
            }
            7 | 10 => events.push(view(&frames)),
            _ => {}
        }
    }
    let journal = fold(&frames).unwrap();
    let mut read: Vec<_> = journal.frames.into_iter().map(triple).collect();
    events.push(json!({"op":"read", "frames":read}));
    check_trace("JournalAtomicity", &events, None);
    read.insert(3, triple(&frames[frames.len() - 2]));
    events.last_mut().unwrap()["frames"] = json!(read);
    check_trace(
        "JournalAtomicity",
        &events,
        Some("SealedGenerationBoundaryExcludesLateWrites"),
    );
}

fn checkpoint_event(op: &str, checkpoint: &CompactionCommitted) -> Value {
    let hash = |blob: &CasBlobRef| blob.blake3.clone();
    json!({"op":op, "canonical_through_entry_id":checkpoint.canonical_through_entry_id,
        "canonical_summary_blob":checkpoint.canonical_summary_blob.as_ref().map(hash),
        "native_compaction_blob":checkpoint.native_compaction_blob.as_ref().map(hash),
        "provider_replay_through_entry_id":checkpoint.provider_replay_through_entry_id,
        "source_binding":checkpoint.source_binding})
}

fn projection(
    branch: &[u64],
    pairs: &[(u64, u64)],
    history: &[CompactionCommitted],
    target: &ReplayAffinity,
) -> Value {
    let replay = compaction::project(branch, pairs, history, target, |_| true).unwrap();
    json!({"op":"project", "target_affinity":target, "blob":replay.blob.map(|b| &b.blake3),
        "through":replay.through, "tail":replay.tail})
}

#[test]
fn compaction_v2() {
    let source = route(Wire::Responses, "codex");
    let branch = [10, 70, 30, 40, 20];
    let pairs = [(2, 3)];
    let mut events = vec![
        json!({"op":"append", "entry_id":10}),
        json!({"op":"pair", "call_entry_id":70, "result_entry_id":30}),
        json!({"op":"append", "entry_id":40}),
        json!({"op":"append", "entry_id":20}),
    ];
    let snapshot = Snapshot {
        head: 20,
        head_revision: 4,
        rewrite_seq: 0,
        stop_generation: 0,
    };
    let mut history = Vec::new();
    let base_seq = carry_cut(branch.len() as u64, 2, &pairs).unwrap();
    for checkpoint in [
        CompactionCommitted {
            base_seq: 1,
            canonical_through_entry_id: 10,
            source_binding: source.clone(),
            canonical_summary_blob: Some(CasBlobRef::new(b"old")),
            native_compaction_blob: None,
            provider_replay_through_entry_id: None,
        },
        CompactionCommitted {
            base_seq,
            canonical_through_entry_id: branch[base_seq as usize - 1],
            source_binding: source.clone(),
            canonical_summary_blob: Some(CasBlobRef::new(b"portable")),
            native_compaction_blob: Some(CasBlobRef::new(b"opaque")),
            provider_replay_through_entry_id: Some(40),
        },
    ] {
        let attempt = Attempt {
            snapshot,
            canonical_through_entry_id: checkpoint.canonical_through_entry_id,
            source_binding: &source,
        };
        events.push(
            json!({"op":"begin", "canonical_through_entry_id":attempt.canonical_through_entry_id,
            "source_binding":attempt.source_binding}),
        );
        let accepted = Response::Summary(Box::new(checkpoint))
            .finish(attempt, snapshot, &branch, &pairs)
            .unwrap()
            .unwrap();
        let frame = Frame::new(
            1,
            history.len() as u64 + 1,
            Entry::CompactionCommitted(accepted),
        )
        .unwrap();
        let decoded = Frame::decode(frame.encode()).unwrap();
        let Entry::CompactionCommitted(saved) = decoded.entry() else {
            unreachable!()
        };
        let mut event = checkpoint_event("compact", saved);
        event["published"] = json!(true);
        events.push(event);
        history.push(saved.clone());
    }
    for target in [
        source.clone(),
        ReplayAffinity {
            account_scope: "other".into(),
            ..source.clone()
        },
        ReplayAffinity {
            endpoint_origin: "other".into(),
            ..source.clone()
        },
        ReplayAffinity {
            enc_affinity_pin: "other".into(),
            ..source.clone()
        },
        route(Wire::GenerateContent, "gemini"),
    ] {
        events.push(projection(&branch, &pairs, &history, &target));
    }
    let mut leaked = events.clone();
    leaked.last_mut().unwrap()["blob"] =
        json!(history[1].native_compaction_blob.as_ref().unwrap().blake3);
    check_trace(
        "CompactionV2",
        &leaked,
        Some("CrossProviderCompactionReadableFallback"),
    );

    let attempt = Attempt {
        snapshot,
        canonical_through_entry_id: 30,
        source_binding: &source,
    };
    events.push(json!({"op":"begin", "canonical_through_entry_id":30, "source_binding":source}));
    events.push(json!({"op":"rewrite"}));
    let current = Snapshot {
        rewrite_seq: 1,
        ..snapshot
    };
    let result =
        Response::Summary(Box::new(history[1].clone())).finish(attempt, current, &branch, &pairs);
    let mut stale = checkpoint_event("compact", &history[1]);
    stale["published"] = json!(matches!(result, Ok(Some(_))));
    events.push(stale);
    let mut published = events.clone();
    published.last_mut().unwrap()["published"] = json!(true);
    check_trace(
        "CompactionV2",
        &published,
        Some("PublishedFromCurrentSnapshot"),
    );

    for (canonical, native) in [(70, 40), (30, 70)] {
        let restored = CompactionCommitted {
            canonical_through_entry_id: canonical,
            provider_replay_through_entry_id: Some(native),
            native_compaction_blob: Some(CasBlobRef::new(b"restored native")),
            canonical_summary_blob: Some(CasBlobRef::new(b"restored summary")),
            ..history[1].clone()
        };
        events.push(checkpoint_event("restore", &restored));
        history.push(restored);
        events.push(projection(&branch, &pairs, &history, &source));
    }
    for (head, new_branch, active_pairs) in [
        (30, &[10, 70, 30, 42][..], &pairs[..]),
        (10, &[10, 80], &[]),
        (0, &[90], &[]),
    ] {
        events.push(json!({"op":"rewind", "entry_id":head}));
        events.push(json!({"op":"append", "entry_id":new_branch.last().unwrap()}));
        events.push(projection(new_branch, active_pairs, &history, &source));
    }
    check_trace("CompactionV2", &events, None);
}

fn overlays(overlay: &ReplayOverlay) -> Vec<Value> {
    overlay
        .committed()
        .iter()
        .map(|r| json!([r.block_hash, r.target_affinity]))
        .collect()
}

#[test]
fn binding_replay() {
    use RetryTerminal::{Cancelled, Completed, Failed, UnexpectedEof};

    let target = route(Wire::Messages, "sonnet");
    let sibling = route(Wire::Messages, "opus");
    let kind = NativeKind::AnthropicThinking { prefix_binding: 1 };
    let hashes = ["a1", "a2", "a3"];
    let history = hashes.map(|hash| native(&target, hash, kind));
    let mut overlay = ReplayOverlay::default();
    let mut events = Vec::new();
    for (attempt, hash, http, terminal) in [
        (1, "a1", 200, Completed),
        (2, "a2", 200, Completed),
        (3, "a3", 200, Failed),
        (4, "a3", 200, UnexpectedEof),
        (5, "a3", 200, Cancelled),
        (6, "a3", 200, Completed),
        (7, "a3", 200, Completed),
        (8, "a3", 200, Completed),
        (9, "a3", 503, Failed),
    ] {
        let context = RetryContext {
            attempt_id: attempt,
            head: 2,
            binding: &target,
        };
        let retry = begin_retry(&history, context, &[], &overlay, hash, 400).unwrap();
        events.push(json!({"op":"reject", "block_hash":hash, "attempt":attempt,
            "head":context.head, "target_affinity":context.binding}));
        events.push(json!({"op":"retry", "http":http, "overlays":overlays(&overlay)}));
        let current = match attempt {
            6 => RetryContext {
                attempt_id: 60,
                ..context
            },
            7 => RetryContext { head: 3, ..context },
            8 => RetryContext {
                binding: &sibling,
                ..context
            },
            _ => context,
        };
        let outcome = retry.finish(current, http, terminal, &mut overlay);
        assert_eq!(outcome.accepted, attempt <= 2);
        if http != 200 {
            continue;
        }
        let name = match terminal {
            Completed => "response.completed",
            Failed => "response.failed",
            UnexpectedEof => "eof",
            Cancelled => "cancelled",
        };
        events.push(
            json!({"op":"terminal", "outcome":name, "attempt":current.attempt_id,
            "head":current.head, "target_affinity":current.binding, "overlays":overlays(&overlay)}),
        );
        if terminal == Failed {
            let mut failed = events.clone();
            failed.last_mut().unwrap()["overlays"]
                .as_array_mut()
                .unwrap()
                .push(json!([hash, target]));
            check_trace("BindingReplay", &failed, Some("NoOverlayOnFailedRetry"));
        }
    }
    for binding in [&target, &sibling] {
        let sent: Vec<_> = affinity::project(&history, binding, &[], &overlay)
            .into_iter()
            .filter_map(|block| block.native)
            .collect();
        events.push(
            json!({"op":"project", "target_affinity":binding, "original":hashes, "sent":sent}),
        );
    }
    for wire in [Wire::GenerateContent, Wire::Interactions] {
        let source = route(wire, "gemini");
        let blocks = [native(&source, "g", NativeKind::GeminiThought)];
        for binding in [
            source.clone(),
            ReplayAffinity {
                account_scope: "other".into(),
                ..source.clone()
            },
            ReplayAffinity {
                enc_affinity_pin: "other".into(),
                ..source.clone()
            },
        ] {
            let sent = affinity::project(&blocks, &binding, &[], &overlay)[0]
                .native
                .as_deref()
                == Some("g");
            events.push(
                json!({"op":"gemini", "block_hash":"g", "source_affinity":source,
                "target_affinity":binding, "sent":sent}),
            );
            if binding != source {
                let mut leaked = events.clone();
                leaked.last_mut().unwrap()["sent"] = json!(true);
                check_trace("BindingReplay", &leaked, Some("GeminiSignatureCompatible"));
            }
        }
    }
    check_trace("BindingReplay", &events, None);
}

fn profile_name(profile: FileEditToolProfile) -> &'static str {
    match profile {
        FileEditToolProfile::ApplyPatch => "codex",
        FileEditToolProfile::CreateEdit => "grok-build",
    }
}

fn completion(pair: &CompletedPair, wire: Wire) -> Value {
    json!({"op":"complete", "entry":pair.call_instance, "ordinal":0,
        "profile":profile_name(pair.source), "name":pair.name, "source":wire,
        "composite":pair.id_format == ToolCallIdFormat::ResponsesComposite,
        "call":pair.call_id, "result":pair.result_id,
        "provider_id":pair.id_format.provider_id(&pair.call_id).unwrap()})
}

fn switch(history: &[CompletedPair], target: Wire, profile: FileEditToolProfile) -> Value {
    let projected = project_pairs(
        history,
        target,
        &DeferredToolsLoaded::default(),
        PatchMode::default(),
    )
    .unwrap();
    let pairs: Vec<_> = projected
        .pairs
        .iter()
        .map(|pair| {
            let original = projected.original(&pair.call_id).unwrap();
            assert_eq!(original.call_instance, pair.call_instance);
            json!({"name":pair.name, "call":pair.call_id, "result":pair.result_id})
        })
        .collect();
    json!({"op":"switch", "profile":profile_name(profile), "target":target,
        "live":profile.live_tools(), "pairs":pairs})
}

#[test]
fn tool_schema_pairing() {
    use FileEditToolProfile::{ApplyPatch, CreateEdit};
    use ToolCallIdFormat::{Opaque, ResponsesComposite};

    let first = CompletedPair::new(
        1,
        ResponsesComposite,
        ApplyPatch,
        "apply_patch",
        "a.b|i",
        "a.b|j",
    );
    let mut events = vec![completion(&first, Wire::Responses)];
    let mut history = vec![first];
    events.push(switch(&history, Wire::Messages, CreateEdit));
    let mut ids = ToolCallIdNormalizer::new(Wire::Messages);
    let alias = ids
        .normalize(1, ResponsesComposite, "a.b|i", None)
        .unwrap()
        .to_owned();
    assert_eq!(events[1]["pairs"][0]["call"], alias);
    for id in [
        alias,
        "x|y".into(),
        "x|y".into(),
        "a".repeat(40),
        "b".repeat(41),
        "c".repeat(64),
        "d".repeat(65),
    ] {
        let item = CompletedPair::new(
            history.len() as u64 + 1,
            Opaque,
            CreateEdit,
            "Edit",
            &id,
            &id,
        );
        events.push(completion(&item, Wire::Chat));
        history.push(item);
    }
    events.push(switch(&history, Wire::Responses, ApplyPatch));
    for (wire, limit) in [
        (Wire::Chat, 40),
        (Wire::Messages, 64),
        (Wire::GenerateContent, 64),
        (Wire::Interactions, 64),
    ] {
        events.push(switch(&history, wire, CreateEdit));
        let mut oversized = events.clone();
        let pair = &mut oversized.last_mut().unwrap()["pairs"][0];
        for field in ["call", "result"] {
            pair[field] = json!("x".repeat(limit + 1));
        }
        check_trace(
            "ToolSchemaPairing",
            &oversized,
            Some("ToolCallIdConformsToTargetRegex"),
        );
    }
    check_trace("ToolSchemaPairing", &events, None);
    events.last_mut().unwrap()["pairs"]
        .as_array_mut()
        .unwrap()
        .pop();
    check_trace(
        "ToolSchemaPairing",
        &events,
        Some("HistoricalForeignToolProfileReplaysCleanly"),
    );
}
