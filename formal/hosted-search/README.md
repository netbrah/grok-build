# formal/hosted-search: hs-u2..u4 state contracts

This is the formal layer for the hosted `tool_search` units on `feat/hosted-tool-search`. The work is split (c): `.grok/skills/verify-grok` owns the live wire shape, and this folder owns the state invariants and the predicates a captured body has to satisfy.

Sources:

- `HOSTED-SEARCH-BRIEF-r1.md` (netbrah/grok-plans `items/ship-gemini-merge/`, `@4f9a73d7`).
- The campaign briefs `hs-u2-decl.md`, `hs-u3-replay.md` and `hs-u4-compact.md` (harness-lab `campaigns/hosted-search/`).
- The job owner's answers `campaigns/hosted-search/FORMAL-ANSWERS.md@b0a45ae6` (harness-lab PR #25).
- First-party wire facts in harness-lab `swarm/hosted-search-impl/HANDOFF-oai-harness.md@0382e12` and `HANDOFF-oai-harness-u2u4.md@b3f06f4` (gpt-6.1-sol, n=1 or 2 per arm).

**Status: r2.** This branch is based on `1bae9f4b` (hs-u1). u2..u4 are spec-only until each lands. For how u1 fits the models, see the handoff.

Why this folder sits here: `formal/` is at the top level, beside `scripts/` and `smoke/`. It is not a cargo member, so it touches no crate and cannot conflict with the unit jobs.

## Run

```bash
cd formal/hosted-search && npm ci && ./run-all.sh   # box: TLC + fast-check + trace checker, about 1 min
./run-all.sh --node-only                            # job Mac: no java, rg or jar; node layers only
./tlc-at-sha.sh <sha> [trace.jsonl ...]             # box: rerun everything at a job head (temp worktree)
node checker/check-trace.mjs <trace.jsonl>          # one captured or encoded-request trace
spec/gen-cfgs.sh                                    # regenerate spec/MC_*.cfg and spec/expect.tsv
```

TLC comes from `$TLA2TOOLS`, default `/workspace/harness-lab/tools/tla2tools.jar` (TLC2 2026.11.19 rev bc1b506). Java options come from `$TLC_JAVA_OPTS`, default `-Xmx1500m`. Each row of `spec/expect.tsv` is either `ok` or the invariant that must be violated. A row passes only on "Model checking completed" or on the expected violation. A run that is killed or incomplete FAILs. For a violated run, the counts show how far TLC got, and the depth is the trace length.

The TLA+ models do not read the Rust code. A run is tied to a commit only by the trace files given to `tlc-at-sha.sh` or `check-trace.mjs`: bodies from that commit's encoded-request tests, or verify-grok captures.

## Layers

| layer | path | proves |
|---|---|---|
| model | `spec/HostedReplay.tla` (u3), `spec/HostedCompactSwitch.tla` (u4) | the invariants hold in every reachable state. `b_*` configs break each one, `wit_*` configs show the states are reachable, and `q_*` configs are open or advisory queries |
| properties | `test/properties.test.mjs` over `lib/model.mjs` | the same contracts hold on generated histories in a reference encoder written from the spec, and every mutant encoder is caught |
| conformance | `lib/contracts.mjs`, `checker/` | a body trace satisfies the contracts. Every `traces/` file must PASS, and every `mutants/` file must FAIL with its named rule |

## Invariants and brief clauses

| invariant (TLA+ / contracts.mjs) | brief clause | broken by |
|---|---|---|
| `U2.ServerBare`, `U2.ExactlyOneDeclaration` | Unit 2: bare `{"type":"tool_search"}` (brief :18, :32) | `m6`, `m12`, fc `server_with_params`, `double_declaration` |
| `U2.DeferLoadingKept` | Unit 2: keep `defer_loading` | `m7`, fc `drop_defer_loading` |
| `U2.ByteIdentical`, `U2.OnlyDeclarationDiffers` | Unit 2: off/client byte-identical | `m8`, fc `client_changed` |
| `ReplayStripsResponseOnly` | Unit 3: "minus `created_by`", on every item (oai :32-36) | `replay_created_by`, `strip_discovery_only`, `m1`, `m13` |
| `U3.AllowListKeys` (`allow_list` lines) | Unit 3: "and any other response-only field". Top-level keys come from the measured 200 replay and the input-param schema (FORMAL-ANSWERS §2). Nested `tools[]` pass through verbatim, and `output_schema: null` there is measured | `m15`. The trace `good-u3-allow-list-nested-null` PASSes |
| `NamespaceKept` | Unit 3: keep `namespace`, **only on a call loaded by a server `tool_search_output`** (its `tools[]` names it). Eager functions are exempt. 400 only while the loading output is present (oai :42-44) | `drop_namespace_*`, `m2`. The trace `good-u3-eager-after-server` PASSes, and `q_NamespaceKeptUnscoped` shows the old rule's false positive |
| `PairingKept` | Unit 3: pairing intact. **Wire rule (Engineering Lead's decision, harness-lab PR #32):** each server call is matched with an unpaired server output anywhere in the input, in either order. Kind and count are checked. Each fc has exactly one output after it. Backed by probes, not proof: first-party gpt-6.1-sol returned 200 for an injected user row, an injected system row and swapped order, n=1 each (`HANDOFF-oai-harness-u2u4.md:19-26@b3f06f4`) | `drop_output_ingest`, `skip_server_replay`, `m3`, `m11`. The F-1 trace `good-u3-f1-injected-row` PASSes |
| `StorageOrderKept` / `U3.StorageOrder` (code-side) | the tree's storage law: a server call groups with the next server output **later** in history (`tool_search.rs:2496-2511`, test `:7602-7628@f8d726a`), and the output that loads a function comes before the call. The provider accepts more, but the code must still produce this | `misorder_replay`, `reorder_replay`, `m4`, `m14`. `b_misorder_replay_wire` shows the wire rule alone accepts a swap |
| `WireAdjacent` (advisory query) | the pre-r2 strict adjacency. Not a gate: the injected and swapped histories returned 200 | expected violated: `q_WireAdjacent`, `m16` |
| `NoClientAnswerForServer` | Unit 3: no client answer for server items | `client_answer`, `m5` |
| `NoLive400` | composite: no replay hits a measured 400 | `400cb`, `400ns` mutants |
| `NoMixedSend` | Unit 4: projected away on a switch, **both directions**. M→R is live: Messages stores `server_tool_use`/`tool_search_tool_result` as Discovery in every mode (`stream/messages.rs:827-855`), and the Codex splice has no kind check (`conversation.rs:2856-2864@f8d726a`) | `project_one_direction` (M→R missing), `project_m_to_r_only` (R→M missing), `today_no_arm`, `m9`, `m10` |
| `SurvivesCompaction` | Unit 4: survive F10. A hosted item leaves history only through a recorded projection drop. Otherwise it is still in history or the compactor was sent it. **Local:** the cut never splits a group, and the retained tail stays verbatim. **Remote v2:** the items are sent and the result is user tail + compaction item (`compaction_utils.rs:1484-1505@f8d726a`). Losing them there is tolerated because the model re-searches (oai-u2u4 :49-55, 2/2) | `compact_drops_hosted`, `cut_anywhere` (pairing) |
| `NoRawAfterRemote` | Unit 4 (FORMAL-ANSWERS §6): no hosted item from before a remote compaction reappears raw after it | `remote_keeps_hosted` |
| ~~`NamespaceBacked`~~ (dropped in r2) | R→M→R leaves a namespaced fc with no loading output. First-party returns 200 with the namespace kept, for both a top-level function and a namespace member (`HANDOFF-oai-harness-u2u4.md:36-47@b3f06f4`, n=1 each). So no invariant applies. The witness `W_NoUnbackedNamespacedSend` shows the shape is reached | witness only |

## Modelling choices

- **Two pairing rules.** `PairingKept` is the wire rule, matched in either order (EL, PR #32). `StorageOrderKept` is the code-side storage law, call before output. A swap passes the first and fails the second (`b_misorder_replay_wire` is ok, `b_misorder_replay` is violated). The probes are n=1, and they do not show that a swapped or injected pair is *used* as a load (oai-u2u4 :60).
- The provider model encodes only measured 400s: `created_by` on any item, and a loaded fc without namespace while its loading output is present. Unpaired or reordered replays are not assumed to return 400, so `PairingKept` is the only guard (`b_drop_output_ingest_400` holds `NoLive400`).
- Projection is a persisted rewrite (`xai-chat-state/src/actor/mutations.rs:770-808@f8d726a`), so a switch back never brings dropped items back.
- Both wires run with `tool_search = "server"`. The model does not cover a mode change between two Responses rows (server ↔ client/off).

## Proposed verify-grok capture checks (wire shape; verify-grok owns them)

1. u2: on the same session, the client and server captures differ only in the `tool_search` entry. The server entry is exactly `{"type":"tool_search"}` (hoisted to `tools[0]`, which is unmeasured for the hosted form), and deferred tools keep `defer_loading:true` (`u2-pair` lines).
2. u2: off and client bodies are byte-identical to a capture of the base binary (`u2-identity` lines).
3. u3: turn 2 replays both server items with no `created_by` and only allow-listed top-level keys, in stored order. The loaded `function_call` keeps its `namespace`, the response is 200, and there is no client `tool_search_output` (`allow_list: true`).
4. u4, **local compaction only**: complete hosted groups in the retained window stay verbatim, and the prefix goes to the summarizer. **Remote v2**: the hosted items are in the compaction request `input`, and the result is user tail + compaction item with no hosted item raw after it. The next turn is expected to re-search (oai-u2u4 :53, 2/2). That is not a failure.
5. u4: R→M→R and M→R send no `tool_search_*` on Messages and no `server_tool_use`/`tool_search_tool_result` on Responses.

## ThinkingCap (apex ruling 13, gates hs-fix-thinking-run)

`spec/ThinkingCap.tla` is standalone. It models one request's assistant messages 1..N, each with a signed-thinking flag, a non-thinking-block flag, an over-cap flag, and the index where the open turn starts. `CAP` picks the drop rule:

- `f8`: today's `strip_thinking_blocks`. `last_idx` is the last assistant (`messages.rs:319-324@f8d726aa`). An older message replays only with verbatim pairs, a non-thinking block and within the cap (`:332`, `:366`). Otherwise it drops (`:381`).
- `fix`: ruling 13. With k = the newest pre-open message that would drop, drop thinking at every message <= k, and never at or after the open turn.
- `fixLastIdx` and `fixPerMsg` are mutants. Each one keeps only one half of the fix.

Invariants: `CapDropIsPrefix` (no kept thinking older than a dropped one), `CapNeverDropsOpenTurn`, `T1` (A, B oversize, C: drops {1,2}) and `T2` (oversize T0 in an open D2 turn: both kept). MaxN = 4 gives 40960 initial states, all checked.

| cfg | CAP | expected | result |
|---|---|---|---|
| MC_tc_fix | fix | ok (all four) | 81920/40960/1 |
| MC_b_cap_f8 | f8 | CapDropIsPrefix | violated, initial state: n=3, sig=<<T,T,F>>, non=<<T,F,F>>, dropped={2} (keeps 1, drops 2: middle drop) |
| MC_b_cap_f8_open | f8 | CapNeverDropsOpenTurn | violated: n=2, open=1, sig[1], ~non[1], dropped={1} |
| MC_b_cap_f8_t1 / _t2 / _w | f8 | T1 / T2 / W_NoKeptAfterDrop | violated |
| MC_tc_mut_lastidx_* | fixLastIdx | prefix ok; CapNeverDropsOpenTurn, T2 violated | as expected |
| MC_tc_mut_permsg_* | fixPerMsg | open ok; CapDropIsPrefix, T1 violated | as expected |

Run with `spec/run-all.sh cap_` and `spec/run-all.sh MC_tc_`. Each run takes under 10 s.
