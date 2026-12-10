# FormLatch code-to-model map @5585a8599 (FOR-8 rerun, kp-u4 merged, grok-build#65)

Model: spec/FormLatch.tla (flag latch, FIX=latch), mutant module spec/FormLatchNoGate.tla. Cites are path:line@5585a8599.
Crate dirs: S = crates/codegen/xai-grok-shell/src, T = crates/codegen/xai-grok-sampling-types/src.
Supersedes the 5 **absent** rows of LATCH-MAP-8b871f3c.md; the 12 present rows there are not re-cited here.

| model action / guard | code @5585a8599 | status |
|---|---|---|
| SelPred latch gate `latchIn => FALSE` | S/session/acp_session_impl/switch_projection.rs:879-890 `settle_native_mode` (latched -> Inactive at :885, before the history demote); primary turn calls it at S/session/acp_session_impl/turn.rs:3257; side call reads a snapshot and never writes it, S/session/acp_session_impl/side_call.rs:191-198 | present |
| d2SentSinceCut set when an Inactive send converts Discovery | turn.rs:3659-3689: Inactive primary request whose items hold any `Discovery` sets `d2_sent_since_cut`, folds the cut index in with `min`, persists via switch_projection.rs:893-899 | present |
| Compact: latch clear iff no D2-sent Discovery stays | S/session/compaction.rs:3452-3477 `update_native_form_latch_after_compaction`, called at :3125 (local) and :1531 (Codex remote): clears latch and cut iff NO `Discovery` item survives in the installed history | present; code is stricter than the model (any surviving Discovery keeps the latch, not only D2-sent ones). That only keeps the latch set longer: safe for NoRawReplayWhileLatched / NoFlipExceptAfterCompaction, and LatchClearsOnlyAtCompaction still holds (clear happens only here) |
| ResumePre / ResumePost: restore the persisted bit | S/session/persistence.rs:1229-1245 `NativeFormLatch::resolve_initial`: `Some(saved)` verbatim (ResumePost), `None` -> latched iff any Discovery (ResumePre, matches `Len(its) > 0`); summary field persistence.rs:1320-1323, read at S/agent/mvp_agent/session_setup.rs:1269 | present |
| ForkSplice: child copies the latch (ruling 9) | spawn: S/agent/mvp_agent/subagent_spawn.rs:250-252 (parent latch snapshot) -> S/agent/subagent/handle_request.rs:1229-1285 (inherited, cut shifted by persistence.rs:1249-1255 `shift_for_insert` for the pre-cut insert) -> S/session/acp_session_impl/spawn.rs:1542; user /fork copy: S/session/storage/jsonl/copy.rs:594-599 (cut dropped when reasoning is stripped) | present |

## TLC rerun (batch-pr117-latch.txt, 25 cfgs)
TLC2 2026.12.06 rev ee917f6 (tla2tools v1.8.0, sha256 28db9aef...), box, `-workers 1`:
`JAVA=java TLA2TOOLS=<jar> JOBS=3 ./run-mac-5b.sh batch-pr117-latch.txt <out>`. Receipt: logs/kpu4-5585a859/summary-latch.tsv.
16 P, 9 V. Verdicts and P counts match logs/pr117-review/summary-review.tsv row for row (0 mismatches).
- FL_latch: 566363 generated / 110212 distinct / depth 16 (F2Safe, LatchClearsOnlyAtCompaction, NoFlipExceptAfterCompaction, NoRawReplayWhileLatched P)
- FL_latch_big: 1990686 / 372388 / 19 (3 P); FL_latch_dsc: 928366 / 178662 / 15 (3 P); FL_latch_boundary: 598163 / 117864 / 16 (2 P, NoFlipExceptAfterCompaction V 3815/1699/6, documented boundary negative)
- mutants killed: clearOnSwitch, resumeLoses, noCut, noSet, noGate (NoFlip, NoRawReplay). FL_mut_noGate__LatchClearsOnlyAtCompaction P as before (644195/126824/16; the gate does not affect clearing).

## kani
No pure latch kernel at 5585a8599: set and cut-fold are inline in the async turn loop (turn.rs:3625-3689), clear is an async method behind a lock and `get_conversation` (compaction.rs:3456-3477), and the only free functions (`resolve_initial`, `shift_for_insert`) live in persistence.rs next to serde types and take `&[ConversationItem]`. No sidecar was added. A sidecar would need an extraction first, like wake_count needed.

## stale cut index (harness-lead question; cite check only)
When compaction leaves a `Discovery` item in place, compaction.rs:3461-3463 returns early, so `thinking_cut_after_item` keeps its old value while the history is replaced. The cut is applied by position only (T/conversation/messages.rs:1689-1695, `item_idx > cut`). Nothing re-bases it except `shift_for_insert` on fork insert. Verdict: conditional. The index stays right only when the surviving Discovery items are a contiguous head prefix kept verbatim (the inherited-prefix re-pin). Any other surviving layout lets the index point at the wrong item. The current models do not cover this. A positional-cut FormLatch variant is a later item.
