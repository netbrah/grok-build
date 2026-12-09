#!/usr/bin/env python3
"""kp-wedge (B_anchor) mutants: apply each one, run the tests that must kill it, restore.

Usage (from the repository root, with a clean tree for the files below):
    python3 scripts/mutants/kp_wedge_mutants.py [--only M1,M2] [--list]

Each mutant is an exact text substitution (it must match exactly `count` times; `count=0`
replaces every match). It is killed when `cargo test` exits non-zero. A mutant marked
`equivalent` is argued not to be killable and is expected to survive. Set CARGO_TARGET_DIR,
RUST_MIN_STACK and SESSION_THREAD_STACK_SIZE as for the gates. The forbidden test
actor::tests::native_history_retention_and_reader_limits is always skipped.
"""
import argparse
import pathlib
import subprocess
import sys

CS = "crates/codegen/xai-chat-state/src"
SH = "crates/codegen/xai-grok-shell/src"
SKIP = ["--skip", "actor::tests::native_history_retention_and_reader_limits"]

MUTANTS = [
    dict(id="M1", rule="step 4: an anchored non-compound checkpoint routes rewrites as compounds",
         file=f"{CS}/actor/mutations.rs",
         old=("checkpoint.compound_lineage\n"
              "                        || (checkpoint.rewrite_anchor().is_some()\n"
              "                            && checkpoint.matches_history(&self.state.conversation).is_ok())"),
         new="checkpoint.compound_lineage",
         pkg="xai-chat-state", tests=["n15w_", "n15_split_non_compound"]),
    dict(id="M2", rule="step 2: prepare_rewrite returns the anchor instead of Incomplete",
         file=f"{CS}/persistence.rs",
         old="                    .or_else(|| self.rewrite_anchor().map(str::to_owned))\n",
         new="",
         pkg="xai-chat-state", tests=["n15w_"]),
    dict(id="M3", rule="step 2: generation 0 stays Incomplete (no anchor at generation 0)",
         file=f"{CS}/persistence.rs",
         old="(!self.compound_lineage && self.record.generation > 0)",
         new="(!self.compound_lineage)",
         pkg="xai-chat-state", tests=["n15w_prepare_rewrite"]),
    dict(id="M4", rule="no chain-rule relaxation: a compound lineage never falls back to an anchor",
         file=f"{CS}/persistence.rs",
         old="(!self.compound_lineage && self.record.generation > 0)",
         new="(self.record.generation > 0)",
         pkg="xai-chat-state", tests=["n15w_prepare_rewrite"]),
    dict(id="M5", rule="step 3 (memory side): CAS on the anchor memory knows (Disk = mak)",
         file=f"{CS}/actor/mutations.rs",
         old="                        != Some(anchor)\n",
         new="                        != Some(anchor)\n                        && false\n",
         pkg="xai-chat-state", tests=["n15w_foreign_head_is_refused"]),
    dict(id="M6", rule="step 1 (in process): an acknowledged ordinary commit records its legacy head",
         file=f"{CS}/actor/mutations.rs",
         old="anchored.legacy_anchor = Some(anchor);",
         new="let _ = anchor;",
         pkg="xai-chat-state", tests=["n15w_anchor_follows"]),
    dict(id="M7", rule="step 1: successors never carry the anchor",
         file=f"{CS}/persistence.rs", count=0,
         old="            next.legacy_anchor = None;\n",
         new="",
         pkg="xai-chat-state", tests=["kp_port_b", "n15w_prepare_rewrite"]),
    dict(id="M8", rule="B_naive: CAS on None at generation > 0 (never commits)",
         file=f"{CS}/persistence.rs",
         old=("Some(\n                self.authority_digest\n                    .clone()\n"
              "                    .or_else(|| self.rewrite_anchor().map(str::to_owned))\n"
              "                    .ok_or(NativeUnavailable::Incomplete)?,\n            );"),
         new="self.authority_digest.clone();",
         pkg="xai-chat-state", tests=["n15w_"]),
    dict(id="M9", rule="step 4 / N1: full replaces go through the guarded settle",
         file=f"{CS}/actor/mutations.rs",
         old="    pub(super) fn replace_conversation_guarded(&mut self, items: Vec<ConversationItem>) {\n        if self.rewrites_settle()",
         new="    pub(super) fn replace_conversation_guarded(&mut self, items: Vec<ConversationItem>) {\n        if false",
         pkg="xai-chat-state", tests=["n15w_repair_history", "n15w_guarded_full", "n15w_system_head"]),
    dict(id="M10", rule="N1: a guarded full replace re-bases token totals like the plain replace",
         file=f"{CS}/actor/mutations.rs",
         old="                    compaction: false,\n                    reseed: true,",
         new="                    compaction: false,\n                    reseed: false,",
         pkg="xai-chat-state", tests=["n15w_guarded_full"]),
    dict(id="M11", rule="step 1 (load): the storage records the legacy head as the anchor",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="        checkpoint.legacy_anchor = Some(digest(&authority_bytes));\n",
         new="",
         pkg="xai-grok-shell", tests=["native_wedge_", "n15w_legacy"]),
    dict(id="M12", rule="step 3: the first CAS on the anchor (B_naive_nocas)",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old=("            if current != write.commit.previous_authority_digest {\n"
              "                return Err(NativeUnavailable::StaleHistory);\n"
              "            }\n            adapter.s3_recover_selected(&native, &chat)?;"),
         new="            adapter.s3_recover_selected(&native, &chat)?;",
         pkg="xai-grok-shell", tests=["native_wedge_first_compound_with_a_foreign_anchor"]),
    dict(id="M13", rule="step 3: the re-CAS after staging, before the authority rename",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old=("            .map(|bytes| digest(&bytes));\n"
              "            if current != write.commit.previous_authority_digest {\n"),
         new=("            .map(|bytes| digest(&bytes));\n"
              "            if false && current != write.commit.previous_authority_digest {\n"),
         pkg="xai-grok-shell", tests=["native_wedge_newer_head"]),
    dict(id="M14", rule="step 3: high_water == previous_generation", equivalent=True,
         why=("the CAS already pins the head's bytes, which contain high_water, and prepare_rewrite "
              "re-derives the commit from that head; no state passes the CAS with another high water"),
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="            if authority.high_water != write.commit.previous_generation {\n                return Err(NativeUnavailable::StaleHistory);\n            }\n            let before = read_before()?;",
         new="            let before = read_before()?;",
         pkg="xai-grok-shell", tests=["native_wedge_", "n15w_legacy"]),
    dict(id="M15", rule="review 6241131452 (1): an I/O error on a native control file is not absent",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old=("    !matches!(\n        std::fs::symlink_metadata(path),\n"
              "        Err(error) if error.kind() == io::ErrorKind::NotFound\n    )"),
         new="    std::fs::symlink_metadata(path).is_ok()",
         pkg="xai-grok-shell", tests=["native_control_file_present"]),
    dict(id="M16", rule="(a) materialized.json is in the existence set (all four checks)",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old='["authority.required", "current.json", "backup.json", "materialized.json"];',
         new='["authority.required", "current.json", "backup.json", "backup.json"];',
         pkg="xai-grok-shell", tests=["native_marker_alone", "n15w_marker_only"]),
    dict(id="M17", rule="(a) the plain rewrite guard counts materialized.json",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                        NATIVE_PUBLISHED_FILES\n                            .into_iter()",
         new='                        ["authority.required", "current.json", "backup.json"]\n                            .into_iter()',
         pkg="xai-grok-shell", tests=["n15w_marker_only"]),
    dict(id="M18", rule="(a) native_generation_sync counts materialized.json",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="for published in NATIVE_PUBLISHED_FILES {",
         new='for published in ["authority.required", "current.json", "backup.json"] {',
         pkg="xai-grok-shell", tests=["native_marker_alone_is_not_a_session"]),
    dict(id="M19", rule="(a) guarded_legacy_replace counts materialized.json",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old='chain(NATIVE_PUBLISHED_FILES) {\n                if native_control_file_present(&native.join(name)) {\n                    return Ok(());',
         new='chain(["authority.required", "current.json", "backup.json"]) {\n                if native_control_file_present(&native.join(name)) {\n                    return Ok(());',
         pkg="xai-grok-shell", tests=["native_marker_alone_refuses_the_guarded_legacy_replace"]),
    dict(id="M20", rule="(a) guard_non_native_history_target counts materialized.json",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old='chain(NATIVE_PUBLISHED_FILES) {\n            if native_control_file_present(&native.join(name)) {\n                return Err(',
         new='chain(["authority.required", "current.json", "backup.json"]) {\n            if native_control_file_present(&native.join(name)) {\n                return Err(',
         pkg="xai-grok-shell", tests=["native_marker_alone_refuses_the_non_native"]),
    dict(id="M21", rule="(b) the /memory prompt publish goes through the guarded settle (N1)",
         file=f"{SH}/session/acp_session_impl/memory_control.rs",
         old="self.chat_state_handle.replace_system_head_guarded(&head).await;",
         new="self.chat_state_handle.replace_system_head(&head).await;",
         pkg="xai-grok-shell", tests=["n15w_memory_toggle"]),
    dict(id="M22", rule="(b) ensure_prefix_ready goes through the guarded settle (N1)",
         file=f"{SH}/session/acp_session_impl/session_setup.rs",
         old="self.chat_state_handle.replace_conversation_guarded(conversation);",
         new="self.chat_state_handle.replace_conversation(conversation);",
         pkg="xai-grok-shell", tests=["n15w_ensure_prefix"]),
    dict(id="M23", rule="(c) the spawn install is replace_conversation_guarded(R) only (formal SpawnInstall.tla)",
         file=f"{SH}/session/acp_session_impl/spawn.rs",
         # 46632f99 put install_deferred_spawned_conversation after it; anchor on the body line.
         old="    chat_state_handle.replace_conversation_guarded(conversation);\n}\n",
         new="    chat_state_handle.replace_conversation(conversation);\n}\n",
         pkg="xai-grok-shell", tests=["n15w_spawn_install"]),
    dict(id="M24", rule="(c) the guarded plain replace checks the chat bytes against memory's `before`",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         # ruling A (d65fb1fd) binds the plain arm's read to `before` for the pre-strip backup, so
         # the before check is dropped by reading the chat file without the length/digest compare.
         old="                let before = if missing_and_empty { Vec::new() } else { read_before()? };\n",
         new=("                let before = if missing_and_empty {\n"
              "                    Vec::new()\n"
              "                } else {\n"
              "                    std::fs::read(&chat).map_err(native_io_error)?\n"
              "                };\n"),
         pkg="xai-grok-shell", tests=["native_wedge_guarded_plain", "native_wedge_plain_rewrite_after_a_foreign_write_is_refused"]),
    dict(id="M25", rule="(d) the on-disk session repair refuses under native authority",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="guard_non_native_history_target(&self.chat_file(info)).map(drop)",
         new="Ok(())",
         pkg="xai-grok-shell", tests=["extensions::repair::tests::disk_repair_refuses"]),
    dict(id="M26", rule="the anchored route needs a checkpoint that still matches memory's history (the 11 stale-checkpoint compaction legs)",
         file=f"{CS}/actor/mutations.rs",
         old="&& checkpoint.matches_history(&self.state.conversation).is_ok())",
         new="&& true)",
         pkg="xai-grok-shell", tests=["native_history_policy_tests::c1_accepted_5_5_retained_allows_compaction"]),
    dict(id="M27", rule="item 2 (stalehead): a plain rewrite beside a legacy head that still describes the chat file is refused",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                        Ok(_) => legacy_head_describes_chat(&adapter, &info, &native, &chat),\n",
         new="                        Ok(_) => false,\n",
         pkg="xai-grok-shell", tests=["n15w_plain_rewrite_beside_a_head_that_still_describes_the_chat_is_refused",
                                       "n15w_bootstrap_timeout_plain_replace_refuses_a_legacy_head"]),
    dict(id="M28", rule="item 2 (stalehead): a plain rewrite beside a stale legacy head lands (no refusal for good)",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                        Ok(_) => legacy_head_describes_chat(&adapter, &info, &native, &chat),\n",
         new="                        Ok(_) => true,\n",
         pkg="xai-grok-shell", tests=["n15w_plain_rewrite_beside_a_stale_legacy_head_lands_after_a_reopen",
                                       "native_history_policy_tests::c1_accepted_5_5_retained_allows_compaction"]),
    dict(id="M43", rule="item 2 (stalehead): the head check uses the normalizing loader on the chat file",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="        .matches_history(&normalized_history(adapter, info, &bytes))\n",
         new="        .matches_history(&xai_chat_state::persistence::native::strict_history_jsonl(&bytes).unwrap_or_default())\n",
         pkg="xai-grok-shell", tests=["native_wedge_plain_rewrite_beside_a_head_describing_a_normalized_file_is_refused"]),
    dict(id="M29", rule="item 3: the settle compares the disk checkpoint with the one memory knows (RESURRECT/LOSE legs)",
         file=f"{CS}/actor/mutations.rs",
         old="if read.checkpoint.as_ref().map(|checkpoint| &checkpoint.bytes) != known {",
         new="if false && read.checkpoint.as_ref().map(|checkpoint| &checkpoint.bytes) != known {",
         pkg="xai-chat-state", tests=["n15w_spawn_install_after"]),
    dict(id="M30", rule="item 3: the spawn install commits as a compound (no unguarded replace)",
         file=f"{CS}/actor/mutations.rs",
         old="let write = if self.native_rewrites_are_compound() {",
         new="let write = if false {",
         pkg="xai-chat-state", tests=["n15w_spawn_install_commits_r_as_a_compound_and_memory_equals_disk"]),
    # ---- kp-wedge item 1 (c_raw): one mutant per arm ----
    dict(id="M31", rule="c_raw: the settle binds the load's raw pin (not memory's encoding)",
         file=f"{CS}/actor/mutations.rs",
         old=".and_then(|pin| pin.before(&before))",
         new=".and_then(|pin| pin.before(&before).filter(|_| false))",
         pkg="xai-grok-shell", tests=["n15x_resumed_old_serializer_file_takes_every_rewrite"]),
    dict(id="M32", rule="c_raw: the spawned actor keeps the pin of the load it starts from",
         file=f"{CS}/actor/mod.rs",
         old="loaded_pin.filter(|pin| {",
         new="loaded_pin.filter(|pin| false && {",
         pkg="xai-grok-shell", tests=["n15x_resumed_old_serializer_file_takes_every_rewrite"]),
    dict(id="M33", rule="c_raw: the pin is used only while memory still starts with the loaded prefix",
         file=f"{CS}/persistence.rs",
         old="            if history_boundary(prefix).ok()? != self.prefix {\n                return None;\n            }\n",
         new="            let _ = prefix;\n",
         pkg="xai-chat-state", tests=["c_raw_pin_before"]),
    dict(id="M34", rule="c_raw: lines appended since the load extend the pinned digest",
         file=f"{CS}/persistence.rs",
         old="            state.update(&tail);\n",
         new="            let _ = &tail;\n",
         pkg="xai-grok-shell", tests=["n15x_resumed_file_takes_a_rewrite_after_an_append"]),
    dict(id="M35", rule="c_raw: a rewrite (whole-file write) clears the pin",
         file=f"{CS}/actor/mutations.rs",
         old="        // The chat file now holds the canonical image (kp-wedge item 1).\n        self.state.native.loaded_pin = None;\n",
         new="",
         pkg="xai-grok-shell", tests=["n15x_resumed_file_takes_a_second_rewrite_after_the_first"]),
    dict(id="M36", rule="c_raw: no durable quarantine, no pin (no rewrite over a lossy load)",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                quarantine_durable = false;\n",
         new="",
         pkg="xai-grok-shell", tests=["n15x_lossy_load_without_a_durable_quarantine_refuses_every_rewrite"]),
    dict(id="M37", rule="c_raw: a lossy load quarantines exactly the bytes it read",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="            if let Err(e) = durable_quarantine(&path, &contents) {",
         new="            if let Err(e) = Ok::<(), io::Error>(()) {",
         pkg="xai-grok-shell", tests=["n15x_lossy_load_quarantines_the_raw_bytes_before_a_rewrite"]),
    dict(id="M38", rule="c_raw: the compound boundary check parses the pinned bytes with the normalizing loader",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="let before_items = normalized_history(&adapter, &info, &before);",
         new="let before_items = xai_chat_state::persistence::native::strict_history_jsonl(&before)?;",
         pkg="xai-grok-shell", tests=["native_wedge_first_compound_over_a_normalized_chat_file_binds_the_raw_bytes"]),
    dict(id="M39", rule="c_raw: the compound storage derives its commit from the raw before bytes",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old=("let derived = previous.prepare_rewrite_from(\n"
              "                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryBefore {\n"
              "                    boundary: before_boundary,\n"
              "                    byte_len: before.len() as u64,\n"
              "                    raw_digest: digest(&before),\n"
              "                },\n"
              "                &before_items,\n"
              "                &image,\n"
              "            )?;"),
         new="let derived = previous.prepare_rewrite(&before_items, &image)?;",
         pkg="xai-grok-shell", tests=["native_wedge_first_compound_over_a_normalized_chat_file_binds_the_raw_bytes"]),
    dict(id="M40", rule="c_raw: a truncation (whole-file write) clears the pin",
         file=f"{CS}/actor/queries.rs",
         old="        self.state.native.loaded_pin = None; // kp-wedge item 1: a whole-file write\n",
         new="",
         pkg="xai-grok-shell", tests=["n15x_resumed_file_takes_a_rewrite_after_a_rewind_and_a_repush"]),
    # ---- class B (formal ruling lab 677c222): the deterministic first-compound asserts kill an anchor drop ----
    # M41 (prepare_rewrite drops the anchor) is not reachable from the class-B fixtures: their
    # checkpoints carry authority_digest, so the anchor fallback (persistence.rs prepare_rewrite_from)
    # is unused there; M2 covers it through n15w_. The class-B asserts kill the routing anchor drop (M42).
    dict(id="M42", rule="class B: the route drops the anchor term (anchored rewrites go plain)",
         file=f"{CS}/actor/mutations.rs",
         old=("checkpoint.compound_lineage\n"
              "                        || (checkpoint.rewrite_anchor().is_some()\n"
              "                            && checkpoint.matches_history(&self.state.conversation).is_ok())"),
         new="checkpoint.compound_lineage",
         pkg="xai-grok-shell", tests=["native_history_response_rewrite_invalidates_item_digest",
                                       "native_history_compaction_reopens_ordinary_history"]),
    # item 6 (formal's strip addendum, lab 76b4b59): the strip-flavor writers settle as intents.
    dict(id="M44", rule="item 6: strips skip the settle and take the strip bypass",
         file=f"{CS}/actor/mutations.rs",
         old=("            let changed = self.queue_strip_rewrite(kind, mutate);\n"
              "            return (changed, (changed > 0).then_some(StripAck::Settle));\n"),
         new="",
         pkg="xai-chat-state", tests=["kpw6_"]),
    dict(id="M45", rule="item 6: memory takes the strip before the ack",
         file=f"{CS}/actor/mutations.rs",
         old="        let changed = mutate(&mut image);\n        if changed == 0 {\n",
         new="        let changed = mutate(&mut image);\n        self.state.conversation = image.clone();\n        if changed == 0 {\n",
         pkg="xai-chat-state", tests=["kpw6_refused_strip_leaves_memory_unstripped"]),
    dict(id="M46", rule="item 6: RewriteHistoryAcked keeps the strip bypass",
         file=f"{CS}/actor/mod.rs",
         old="                if self.rewrites_settle() {\n",
         new="                if false {\n",
         pkg="xai-chat-state", tests=["kpw6_rewrite_history_acked_goes_through_the_settle"]),
    dict(id="M47", rule="item 6: a settled strip replies Applied whatever the settle did",
         file=f"{CS}/actor/mutations.rs",
         old="                let outcome = if self.settle_native_rewrite().await {\n",
         new="                let outcome = if { self.settle_native_rewrite().await; true } {\n",
         pkg="xai-chat-state", tests=["kpw6_refused_strip_leaves_memory_unstripped"]),
    # item 4 (c_raw map): NoClobber on the compound arm, crash recovery of the quarantine.
    dict(id="M48", rule="item 4: the compound rewrite re-checks `before` before the authority rename (NoClobber race)",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old=("            read_before()?;\n"
              "            adapter\n"
              "                .native_phase(\"authority_rename\")\n"),
         new=("            adapter\n"
              "                .native_phase(\"authority_rename\")\n"),
         pkg="xai-grok-shell", tests=["native_wedge_compound_rewrite_after_a_foreign_write_is_refused"]),
    dict(id="M50a", rule="item 4: the compound rewrite checks `before` (nofollow, exact bytes) before it writes any native file",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         # Compound arm only: the plain arm's `let before = read_before()?;` is at 16 spaces, which
         # contains the 12-space form; anchoring on the newline keeps the match to the compound line.
         old="\n            let before = read_before()?;\n",
         new="\n            let before = std::fs::read(&chat).map_err(|_| NativeUnavailable::StaleHistory)?;\n",
         pkg="xai-grok-shell", tests=["native_wedge_compound_rewrite_over_a_reserialized_chat_refuses_as_stale",
                                      "native_wedge_compound_rewrite_over_a_symlinked_chat_writes_no_native_file",
                                      "native_wedge_compound_rewrite_after_a_foreign_write_is_refused"]),
    dict(id="M50b", rule="item 4 / ruling A: the plain arm checks `before` (nofollow, exact bytes) before the backup and the write",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                let before = if missing_and_empty { Vec::new() } else { read_before()? };\n",
         new=("                let before = if missing_and_empty {\n"
              "                    Vec::new()\n"
              "                } else {\n"
              "                    std::fs::read(&chat).map_err(|_| NativeUnavailable::StaleHistory)?\n"
              "                };\n"),
         pkg="xai-grok-shell", tests=["native_wedge_guarded_plain_replace_refuses_a_resumed_legacy_file",
                                      "native_wedge_plain_rewrite_after_a_foreign_write_is_refused"]),
    dict(id="M49", rule="item 4: a restart reuses the quarantine copy of the same bytes",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="        let same = std::fs::read(&quarantine).is_ok_and(|existing| existing == contents);\n",
         new="        let same = false;\n",
         pkg="xai-grok-shell", tests=["native_wedge_lossy_load_after_a_crash_reuses_the_quarantine_and_rewrites"]),
    # item 6 ruling A: the pre-strip backup inside the settle.
    dict(id="M51", rule="ruling A: the settle does not ask the storage for the pre-strip backup",
         file=f"{CS}/actor/mutations.rs",
         old="            let rewrite = rewrite.with_pre_strip_backup(intent.strip_backup);\n",
         new="            let rewrite = rewrite.with_pre_strip_backup(false);\n",
         pkg="xai-chat-state", tests=["kpw6b_a_landed_strip_has_its_pre_strip_backup"]),
    dict(id="M52", rule="ruling A: the plain arm ignores a failed backup",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                    durable_pre_strip_backup(&chat, &before).map_err(pre_strip_backup_error)?;\n",
         new="                    let _ = durable_pre_strip_backup(&chat, &before);\n",
         pkg="xai-grok-shell", tests=["native_wedge_strip_rewrite_refuses_when_the_backup_cannot_be_made_durable"]),
    dict(id="M53", rule="ruling A: the compound arm ignores a failed backup",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                durable_pre_strip_backup(&chat, &before).map_err(pre_strip_backup_error)?;\n            }\n",
         new="                let _ = durable_pre_strip_backup(&chat, &before);\n            }\n",
         pkg="xai-grok-shell", tests=["native_wedge_strip_rewrite_refuses_when_the_backup_cannot_be_made_durable"]),
    dict(id="M54", rule="ruling A: the backup is not made durable (no file fsync)",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="    file.write_all(bytes)?;\n    super::sync_file_durable(&file)?;\n",
         new="    file.write_all(bytes)?;\n",
         pkg="xai-grok-shell", tests=["native_wedge_strip_rewrite_writes_the_pre_strip_backup"],
         equivalent=True, why="a file fsync is not observable without a crash; the crash matrix does not cover this path"),
    dict(id="M55", rule="ruling A: the backup holds memory's bytes instead of the verified pre-strip bytes",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="    file.write_all(bytes)?;\n    super::sync_file_durable(&file)?;\n",
         new="    file.write_all(&bytes[..bytes.len() / 2])?;\n    super::sync_file_durable(&file)?;\n",
         pkg="xai-grok-shell", tests=["native_wedge_strip_rewrite_writes_the_pre_strip_backup"]),
    # formal kp-wedge verdict (lab f19e570): the torn quarantine copy (LoadNormalizeQ).
    dict(id="M56", rule="quarantine: the copy is written in place (no staging + rename), so a crash can tear it",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old=("    let mut file = OpenOptions::new()\n"
              "        .write(true)\n"
              "        .create(true)\n"
              "        .truncate(true)\n"
              "        .open(&staging)?;\n"),
         new=("    let staging = quarantine.clone();\n"
              "    let mut file = OpenOptions::new()\n"
              "        .write(true)\n"
              "        .create_new(true)\n"
              "        .open(&staging)?;\n"),
         pkg="xai-grok-shell", tests=["native_wedge_lossy_load_after_a_torn_quarantine_copy_recovers_and_rewrites"]),
    dict(id="M57", rule="quarantine: a non-regular quarantine name (a symlink) is replaced instead of refused",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="        Ok(meta) if !meta.file_type().is_file() => {\n",
         new="        Ok(meta) if meta.file_type().is_dir() => {\n",
         pkg="xai-grok-shell", tests=["n15x_lossy_load_without_a_durable_quarantine_refuses_every_rewrite",
                                      "native_wedge_lossy_load_with_a_symlinked_digest_quarantine_hands_out_no_pin"]),
    dict(id="M58", rule="quarantine: a differing digest-named copy is kept (a torn copy is trusted)",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="        Ok(_) if std::fs::read(&quarantine)? == contents => {\n",
         new="        Ok(_) => {\n",
         pkg="xai-grok-shell", tests=["native_wedge_lossy_load_after_a_torn_quarantine_copy_recovers_and_rewrites"]),
    # formal b2: a backup failure replies WriteFailed directly.
    dict(id="M59", rule="b2: a backup failure goes through the landed read (Indeterminate when it cannot answer)",
         file=f"{CS}/actor/mutations.rs",
         old="                Ok(Ok(Err(NativeUnavailable::StaleHistory | NativeUnavailable::BackupNotDurable))) => {\n",
         new="                Ok(Ok(Err(NativeUnavailable::StaleHistory))) => {\n",
         pkg="xai-chat-state", tests=["kpw6b_a_backup_failure_replies_write_failed_without_the_landed_read"]),
    dict(id="M60", rule="b2: the storage reports a backup failure as an unknown I/O outcome",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="durable_pre_strip_backup(&chat, &before).map_err(pre_strip_backup_error)?;",
         new="durable_pre_strip_backup(&chat, &before).map_err(native_io_error)?;",
         count=2,
         pkg="xai-grok-shell", tests=["native_wedge_strip_rewrite_refuses_when_the_backup_cannot_be_made_durable"]),
    # formal SpawnWake v2 option 3: the wake's install is deferred until WakeStart is durable.
    dict(id="M61", rule="wake: the spawn installs at spawn (not deferred)",
         file=f"{SH}/session/acp_session_impl/spawn.rs",
         old="        if startup_hints.defer_history_install {\n",
         new="        if false {\n",
         pkg="xai-grok-shell", tests=["unacked_wake_start_and_abort_fail_closed_without_parking_runner",
                  "unacked_wake_of_a_legacy_child_without_a_system_line_leaves_the_chat_file_unpublished"]),
    dict(id="M62", rule="wake: a failed deferred install is ignored (the wake goes on)",
         file=f"{SH}/agent/subagent/handle_request.rs",
         old="                            installed\n                        }\n                    };\n",
         new="                            true\n                        }\n                    };\n",
         pkg="xai-grok-shell", tests=["failed_deferred_history_install_aborts_the_wake_like_a_flush_miss"]),
    dict(id="M63", rule="wake: the deferred install is dropped (never installed, reported as landed)",
         file=f"{SH}/session/acp_session_impl/spawn.rs",
         old=("    chat_state_handle\n"
              "        .replace_conversation_guarded_acked(conversation)\n"
              "        .await\n"),
         new=("    let _ = (chat_state_handle, conversation);\n"
              "    true\n"),
         pkg="xai-grok-shell", tests=["kpw_deferred_wake_install_"]),
    dict(id="M64", rule="wake: the acked guarded replace replies before its settle",
         file=f"{CS}/actor/mod.rs",
         old=("            ChatStateCommand::ReplaceConversationGuardedAcked { items, reply } => {\n"
              "                self.replace_conversation_guarded(items);\n"
              "                let installed = if self.state.native.pending_rewrite.is_some() {\n"),
         new=("            ChatStateCommand::ReplaceConversationGuardedAcked { items, reply } => {\n"
              "                self.replace_conversation_guarded(items);\n"
              "                let installed = if false {\n"),
         pkg="xai-chat-state", tests=["kpw6c_"]),
    # formal SummaryAgree: an aborted wake restores only the wake-owned summary fields.
    dict(id="M67", rule="wake abort: restores the whole prior summary.json again (ILATE/CREJ summary vs chat file)",
         file=f"{SH}/session/storage/summary_write.rs",
         old="        Some(bytes) => bytes?,\n",
         new="        Some(_) => prior.summary_bytes.clone(),\n",
         pkg="xai-grok-shell", tests=["aborted_wake_after_"]),
    dict(id="M68", rule="wake abort: a wake-owned field (next_trace_turn) is not restored",
         file=f"{SH}/session/storage/summary_write.rs",
         old="        current.next_trace_turn = before.next_trace_turn;\n",
         new="",
         pkg="xai-grok-shell", tests=["rejected_deferred_start_restores_prior_without_publication",
                                      "failed_deferred_history_install_aborts_the_wake_like_a_flush_miss"]),
    # Fresh spawn: a missing chat file with an empty `before` is the empty history.
    dict(id="M65", rule="fresh spawn: a missing chat file is stale even for an empty `before`",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                let before = if missing_and_empty { Vec::new() } else { read_before()? };\n",
         new="                let before = read_before()?;\n",
         pkg="xai-grok-shell", tests=["native_wedge_guarded_plain_replace_over_a_missing_chat_file_lands",
                                      "fresh_subagent_spawn_sends_its_system_prompt"]),
    dict(id="M66", rule="fresh spawn: a missing chat file passes for any `before`",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                let missing_and_empty = rewrite.before.byte_len == 0\n                    && rewrite.before.raw_digest == digest(b\"\")\n",
         new="                let missing_and_empty = true\n",
         pkg="xai-grok-shell", tests=["native_wedge_guarded_plain_replace_over_a_missing_chat_file_expecting_bytes_refuses"]),
]


def run(m):
    path = pathlib.Path(m["file"])
    text = path.read_text()
    found = text.count(m["old"])
    want = m.get("count", 1)
    if found == 0 or (want and found != want):
        return "NO-MATCH", f"{found} matches"
    path.write_text(text.replace(m["old"], m["new"]))
    try:
        cmd = ["cargo", "test", "-p", m["pkg"], "--lib", "--", *m["tests"], *SKIP]
        result = subprocess.run(cmd, capture_output=True, text=True)
        out = result.stdout + result.stderr
        summary = [l for l in out.splitlines() if l.startswith("test result") or l.startswith("error")]
        killed = result.returncode != 0
        return ("KILLED" if killed else "SURVIVED"), (summary[-1] if summary else "")
    finally:
        path.write_text(text)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--only")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--check-anchors", action="store_true", help="verify every anchor matches `count` times; run no tests")
    args = parser.parse_args()
    chosen = [m for m in MUTANTS if not args.only or m["id"] in args.only.split(",")]
    if args.list:
        for m in chosen:
            print(m["id"], m["rule"], "->", " ".join(m["tests"]))
        return 0
    if args.check_anchors:
        bad_anchors = 0
        for m in chosen:
            found = pathlib.Path(m["file"]).read_text().count(m["old"])
            want = m.get("count", 1)
            if found == 0 or (want and found != want):
                bad_anchors += 1
                print(f"{m['id']}\tanchor matches {found}x, want {want or '>=1'}")
        print(f"{len(chosen) - bad_anchors}/{len(chosen)} anchors ok")
        return 1 if bad_anchors else 0
    dirty = subprocess.run(["git", "diff", "--quiet", "--", *{m["file"] for m in chosen}])
    if dirty.returncode != 0:
        print("refusing: the mutated files have uncommitted changes", file=sys.stderr)
        return 2
    bad = 0
    harness = 0
    for m in chosen:
        status, detail = run(m)
        if status == "NO-MATCH":
            harness += 1
            print(f"{m['id']}\tNO-MATCH\tHARNESS-FAILURE\t{m['rule']}\t{detail}", flush=True)
            continue
        expect = "SURVIVED" if m.get("equivalent") else "KILLED"
        ok = status == expect
        bad += not ok
        note = f" (equivalent: {m['why']})" if m.get("equivalent") else ""
        print(f"{m['id']}\t{status}\t{'ok' if ok else 'UNEXPECTED'}\t{m['rule']}\t{detail}{note}", flush=True)
    if harness:
        print(f"{harness} mutant anchor(s) did not match: harness failure, not a survivor", file=sys.stderr)
        return 3
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
