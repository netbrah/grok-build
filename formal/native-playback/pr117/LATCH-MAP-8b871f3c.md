# FormLatch code-to-model map @8b871f3c (FOR-8 scope 1, ruling 8.1)

Model: spec/FormLatch.tla (flag latch, FIX=latch). All cites are path:line@8b871f3c (feat/native-playback tip, read-only).
Crate dirs: S = crates/codegen/xai-grok-shell/src, C = crates/codegen/xai-chat-state/src, T = crates/codegen/xai-grok-sampling-types/src.

**Headline: the latch does not exist in the code at 8b871f3c.** `git grep -i -E "d2_sent|latch"` over S/, C/, T/ finds only unrelated
latches (heap profile, remote config). FormLatch is a spec for kp-u4. No path:line can be cited for set, clear, persist, resume or fork-copy.
What exists is the surface the latch will sit on; the rows below say which.

| model action / guard | code @8b871f3c | status |
|---|---|---|
| Turn: mode decided at first request of a prompt | S/session/acp_session_impl/turn.rs:3234-3249 (`stored_native_requirement` None -> vote -> settle) | present |
| Continue: mode sticky within the prompt (`curMode`, MUT unsticky) | turn.rs:2933 (decl), :3234-3236 (`if let Some(stored)` reuse) | present |
| SelPred base (row.b = msgs, sst, searchable, ~HasCli) | S/session/acp_session_impl/switch_projection.rs:725 `row_native_history_eligible`; :608 `vote_native_history`; :547 `demote_selected_for_client_discovery` | present |
| production pin (selector answers Inactive) | switch_projection.rs:799-808 `row_selector_opted_in` (false outside cfg(test)); :815-829 `select_native_history` | present; lifted by kp-u4 |
| SelPred latch gate `latchIn => FALSE` | `select_native_history` (:815-819) takes (backend, supports_search_tool, has_searchable_tools): no latch input | **absent** |
| Send raw form (Selected, server kinds) | T/conversation/messages.rs:1458-1490 (`native_messages_selected` and ServerToolUse/ToolSearchToolResult push raw block) | present |
| Send D2 form (Inactive / other kinds) | messages.rs:1491-1500 (`match item.kind()` converts to client discovery) | present |
| d2SentSinceCut set when an Inactive send converts Discovery | none | **absent** |
| Compact, local path: replacement then prefix handling | S/session/compaction.rs:2954-2972 (`prefix_len` 0 once `prefix_released`; else `resolve_forked_compacted_history`) | present |
| Compact, fork child re-pins inherited prefix verbatim (ruling 9/10) | compaction.rs:696 `preserve_inherited_prefix`; :1060-1075 `resolve_forked_compacted_history` -> `Ok(preserved)` | present |
| Compact, fork child RELEASES prefix (not in FormLatch) | compaction.rs:1076-1089 (preserved prefix over threshold -> `prefix_released`, returns `release_candidate`); :1494-1501 (`install_codex_remote_compacted_history` :1370, prefix released) | present, modelled by FormLatchRelease |
| Compact: latch clear iff no D2-sent Discovery stays | none | **absent** |
| `for_compaction` empties recent_messages (FormLatch header cites :868@5b1fcd2d) | C/compaction_utils.rs:898-907 | drifted (:868 -> :898); it is the compaction context struct, not Discovery rows |
| history_boundary of the last Selected commit (LATCHSRC=boundary) | C/persistence.rs:2320 `history_boundary`; C/actor/mod.rs:194,1498,1732,1816,1922 | present |
| ModelBoundStrip drops Reasoning + BackendToolCall, keeps Discovery (latch survives, ruling 8) | C/actor/mutations.rs:1484-1496 `strip_model_bound_history` (`HistoryRewrite::ModelBoundStrip` :78) | present; FormLatch Switch does not drop thinking blocks, which only adds blocks (superset, conservative for the three invariants) |
| ResumePre / ResumePost: restore the persisted bit | none (no bit) | **absent** |
| ForkSplice: child copies the latch (ruling 9) | none (no bit) | **absent** |

Reading: the three invariants are properties of the *design* in rulings 8-10. 5 of the 17 rows are absent (the whole latch bit lifecycle: gate, set, clear, resume, fork-copy); the code cannot refute or confirm them until kp-u4 lands.
Rerun this file's cfgs against the kp-u4 tip; the cites above that say "absent" are the checklist for the kp-u4 review.
