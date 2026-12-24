mod support;

use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use support::{native, route};
use xai_grok_session_kernel::{
    Wire,
    affinity::{self, NativeKind, ReplayOverlay, RetryContext, RetryTerminal, begin_retry},
    chain::fold,
    compaction::{self, CompactionCommitted, Target, carry_cut},
    frame::{CasBlobRef, Frame, JournalEntryKind as Entry, LeaseAcquired, TxBatch},
    pairing::{
        CompletedPair, DeferredToolsLoaded, FileEditToolProfile, PatchMode, ToolCallIdFormat,
        project_pairs,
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
        assert!(stderr.contains(&format!("got {name}")), "{stderr}");
    } else {
        assert_eq!(output.stdout, b"PASS 1 traces\n");
    }
}

fn triple(frame: &Frame) -> Value {
    json!([frame.generation(), frame.seq(), frame.crc32c()])
}

#[test]
fn journal_atomicity() {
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
    let mut disk = vec![acquire(1, &[])];
    disk.push(Frame::new(1, 2, Entry::TxBatch(TxBatch::new(1, 0, vec![]))).unwrap());
    disk.push(acquire(2, &disk));
    disk.push(Frame::new(2, 4, Entry::LeaseReleased).unwrap());
    disk.push(acquire(3, &disk));
    disk.push(Frame::new(1, 3, Entry::TurnCommitted).unwrap());
    disk.push(Frame::new(2, 5, Entry::TurnCommitted).unwrap());
    let bytes: Vec<u8> = disk.iter().flat_map(Frame::encode).copied().collect();
    let frames: Vec<_> = bytes
        .split_inclusive(|&b| b == b'\n')
        .map(|line| Frame::decode(line).unwrap())
        .collect();
    let mut events = Vec::new();
    for frame in &frames {
        let event = match frame.entry() {
            Entry::LeaseAcquired(header) => json!({
                "op": "lease", "gen": frame.generation(), "crc": frame.crc32c(),
                "prev_gen": header.prev_cut.map_or(0, |cut| cut.prev_gen),
                "prev_end_seq": header.prev_cut.map_or(0, |cut| cut.accepted_through_seq),
                "prev_end_crc32c": header.prev_cut.map_or(0, |cut| cut.accepted_tail_crc32c),
            }),
            _ => {
                json!({"op": "frame", "gen": frame.generation(), "seq": frame.seq(), "crc": frame.crc32c()})
            }
        };
        events.push(event);
    }
    let journal = fold(&frames).unwrap();
    let mut read: Vec<_> = journal.frames.into_iter().map(triple).collect();
    events.push(json!({"op": "read", "frames": read}));
    check_trace("JournalAtomicity", &events, None);
    read.insert(2, triple(&frames[5]));
    events.last_mut().unwrap()["frames"] = json!(read);
    check_trace(
        "JournalAtomicity",
        &events,
        Some("SealedGenerationBoundaryExcludesLateWrites"),
    );
}

#[test]
fn compaction_v2() {
    let branch = [10, 70, 30, 40, 20, 60];
    let pairs = [(2, 3)];
    let checkpoints = [
        CompactionCommitted {
            base_seq: 1,
            canonical_summary_blob: Some(CasBlobRef::new(b"summary")),
            native_compaction_blob: None,
            provider_replay_through_entry_id: None,
        },
        CompactionCommitted {
            base_seq: carry_cut(branch.len() as u64, 2, &pairs).unwrap(),
            canonical_summary_blob: None,
            native_compaction_blob: Some(CasBlobRef::new(b"opaque")),
            provider_replay_through_entry_id: Some(40),
        },
    ];
    let hash = |blob: &CasBlobRef| blob.blake3.clone();
    for history in [&checkpoints[..], &checkpoints[1..]] {
        let mut events = Vec::new();
        for c in history {
            events.push(json!({
                "op": "compact", "base": branch[c.base_seq as usize - 1],
                "canonical_summary_blob": c.canonical_summary_blob.as_ref().map(hash),
                "native_compaction_blob": c.native_compaction_blob.as_ref().map(hash),
                "provider_replay_through_entry_id": c.provider_replay_through_entry_id,
            }));
        }
        for target in [Target::Codex, Target::Gemini, Target::Claude] {
            let replay = compaction::project(&branch, &pairs, history, target).unwrap();
            events.push(json!({"op":"project", "target":format!("{target:?}"),
                "blob":replay.blob.map(hash), "through":replay.through}));
        }
        check_trace("CompactionV2", &events, None);
        events.last_mut().unwrap()["blob"] =
            json!(checkpoints[1].native_compaction_blob.as_ref().map(hash));
        check_trace(
            "CompactionV2",
            &events,
            Some("CrossProviderCompactionReadableFallback"),
        );
    }
}

#[test]
fn binding_replay() {
    let target = route(Wire::Messages, "sonnet");
    let kind = NativeKind::AnthropicThinking { prefix_binding: 1 };
    let hashes = ["a1", "a2"];
    let history = hashes.map(|hash| native(&target, hash, kind));
    let mut overlay = ReplayOverlay::default();
    let mut events = Vec::new();
    for (attempt_id, hash, status, terminal) in [
        (1, "a1", 200, RetryTerminal::Completed),
        (2, "a2", 503, RetryTerminal::Failed),
    ] {
        let context = RetryContext {
            attempt_id,
            head: 2,
            binding: &target,
        };
        let retry = begin_retry(&history, context, &[], &overlay, hash, 400).unwrap();
        events.push(
            json!({"op":"reject", "block_hash":hash, "target_affinity":target.wire_model_id}),
        );
        let outcome = retry.finish(context, status, terminal, &mut overlay);
        assert_eq!(outcome.accepted, terminal == RetryTerminal::Completed);
        let committed: Vec<_> = overlay
            .committed()
            .iter()
            .map(|r| [&r.block_hash, &r.target_affinity.wire_model_id])
            .collect();
        events.push(json!({"op":"retry", "http":status, "overlays":committed}));
    }
    let mut failed = events.clone();
    failed.last_mut().unwrap()["overlays"]
        .as_array_mut()
        .unwrap()
        .push(json!(["a2", target.wire_model_id]));
    check_trace("BindingReplay", &failed, Some("NoOverlayOnFailedRetry"));
    for binding in [target, route(Wire::Messages, "opus")] {
        let sent: Vec<_> = affinity::project(&history, &binding, &[], &overlay)
            .into_iter()
            .filter_map(|block| block.native)
            .collect();
        events.push(json!({
            "op": "project", "target_affinity":binding.wire_model_id,
            "original": hashes, "sent": sent,
        }));
    }
    check_trace("BindingReplay", &events, None);
}

#[test]
fn tool_schema_pairing() {
    use FileEditToolProfile::{ApplyPatch, CreateEdit};
    let profile_name = |profile| match profile {
        ApplyPatch => "codex",
        CreateEdit => "grok-build",
    };
    let mut history = Vec::new();
    let mut events = Vec::new();
    for (profile, target, completed) in [
        (
            CreateEdit,
            Wire::Messages,
            Some(CompletedPair::new(
                1,
                ToolCallIdFormat::ResponsesComposite,
                ApplyPatch,
                "apply_patch",
                "a.b|i",
                "a.b|j",
            )),
        ),
        (
            ApplyPatch,
            Wire::Responses,
            Some(CompletedPair::new(
                2,
                ToolCallIdFormat::Opaque,
                CreateEdit,
                "Edit",
                "call2",
                "call2",
            )),
        ),
        (CreateEdit, Wire::Messages, None),
        (ApplyPatch, Wire::Interactions, None),
        (CreateEdit, Wire::GenerateContent, None),
        (ApplyPatch, Wire::Chat, None),
    ] {
        if let Some(item) = completed {
            events.push(json!({
                "op":"complete", "profile":profile_name(item.source),
                "name":item.name, "call":item.call_id, "result":item.result_id,
            }));
            history.push(item);
        }
        let projected = project_pairs(
            &history,
            target,
            &DeferredToolsLoaded::default(),
            PatchMode::default(),
        )
        .unwrap();
        let pairs: Vec<_> = projected
            .pairs
            .iter()
            .map(|pair| json!({"name":pair.name, "call":pair.call_id, "result":pair.result_id}))
            .collect();
        events.push(json!({
            "op":"switch", "profile":profile_name(profile), "target":target,
            "live":profile.live_tools(), "pairs":pairs,
        }));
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
