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
         old="checkpoint.compound_lineage || checkpoint.rewrite_anchor().is_some()",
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
         old="    chat_state_handle.replace_conversation_guarded(conversation);\n}\n\n#[allow(clippy::too_many_arguments)]\npub(crate) async fn spawn_session_actor(",
         new="    chat_state_handle.replace_conversation(conversation);\n}\n\n#[allow(clippy::too_many_arguments)]\npub(crate) async fn spawn_session_actor(",
         pkg="xai-grok-shell", tests=["n15w_spawn_install"]),
    dict(id="M24", rule="(c) the guarded plain replace checks the chat bytes against memory's `before`",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                read_before()?;\n                super::write_bytes_atomic(&chat, &rewrite.image_bytes)",
         new="                super::write_bytes_atomic(&chat, &rewrite.image_bytes)",
         pkg="xai-grok-shell", tests=["native_wedge_guarded_plain"]),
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
    dict(id="M27", rule="item 2: a plain rewrite memory routed without a checkpoint refuses under a legacy head",
         file=f"{SH}/session/storage/jsonl/mod.rs",
         old="                                || !rewrite.over_known_checkpoint\n",
         new="",
         pkg="xai-grok-shell", tests=["n15w_bootstrap_timeout_plain_replace_refuses_a_legacy_head"]),
    dict(id="M28", rule="item 2: the actor marks its stale-checkpoint plain rewrite as over a known checkpoint",
         file=f"{CS}/actor/mutations.rs",
         old="if write.is_none() && self.state.native.checkpoint.is_some() {",
         new="if false {",
         pkg="xai-grok-shell", tests=["native_history_policy_tests::c1_accepted_5_5_retained_allows_compaction"]),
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
    args = parser.parse_args()
    chosen = [m for m in MUTANTS if not args.only or m["id"] in args.only.split(",")]
    if args.list:
        for m in chosen:
            print(m["id"], m["rule"], "->", " ".join(m["tests"]))
        return 0
    dirty = subprocess.run(["git", "diff", "--quiet", "--", *{m["file"] for m in chosen}])
    if dirty.returncode != 0:
        print("refusing: the mutated files have uncommitted changes", file=sys.stderr)
        return 2
    bad = 0
    for m in chosen:
        status, detail = run(m)
        expect = "SURVIVED" if m.get("equivalent") else "KILLED"
        ok = status == expect
        bad += not ok
        note = f" (equivalent: {m['why']})" if m.get("equivalent") else ""
        print(f"{m['id']}\t{status}\t{'ok' if ok else 'UNEXPECTED'}\t{m['rule']}\t{detail}{note}", flush=True)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
