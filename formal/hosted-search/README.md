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
# Rust receipt: give --exact the FULL test path; a short name with --exact runs 0 tests and writes nothing, e.g.
#   FORMAL_TRACE_OUT=<out> cargo test -p xai-grok-sampling-types --lib conversation::hosted_search_u2::u2_hosted_declaration -- --exact   # check "running 1 test"
spec/gen-cfgs.sh                                    # regenerate spec/MC_*.cfg and spec/expect.tsv
```

TLC comes from `$TLA2TOOLS`, default `/workspace/harness-lab/tools/tla2tools.jar` (TLC 1.8.0). Java options come from `$TLC_JAVA_OPTS`, default `-Xmx1500m`. Each row of `spec/expect.tsv` is either `ok` or the invariant that must be violated. A row passes only on "Model checking completed" or on the expected violation. A run that is killed or incomplete FAILs. For a violated run, the counts show how far TLC got, and the depth is the trace length.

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
| `U2.ServerBare`, `U2.ExactlyOneDeclaration` | Unit 2: bare `{"type":"tool_search"}` (brief :18, :32). r5 (EL 2026-11-30, hs-live P2): a Server row declares iff at least one tool has `defer_loading:true`. With zero deferred tools there is no declaration and the body equals the Off body, because the provider answers a declaration with no deferred tool with a 400. r6: deferred namespace members count (docs `tools-tool-search.md:20`; 200 captures `P1-mini/mcp_hosted_t1`, `u2u4-sol/t1_ns` have members as the only deferred tools); `defer_loading` on the namespace object does not | `m6`, `m12`, `m21`, `m27`, `m29` (`expect ONLY`), fc `server_with_params`, `double_declaration`, `declare_without_deferred`, `members_not_counted`. Positive trace: `good-u2-server-deferred-iff` |
| `U2.DeferLoadingKept` | Unit 2: keep `defer_loading`. r6: names in `deferred` are looked up among namespace members too | `m7` (r6: `expect ONLY`, a second deferred tool keeps the declaration legal), `m30`, fc `drop_defer_loading` |
| `U2.ByteIdentical`, `U2.OnlyDeclarationDiffers` | Unit 2: off/client byte-identical. r6: the F2 delta (`mcp__` namespaces added, `search_tool`/`use_tool` withheld) is set aside only on an eligible pair (`dialect:"codex"`, >=1 MCP member); every other pair, untagged included, stays byte-strict | `m8`, `m28` (`expect ONLY`), fc `client_changed`, `gate_too_wide`, `bridge_withheld_everywhere` |
| `U2.NoDoubleExposure`, `.NamespaceDefer`, `.BridgeWithheld` (r6, F2: harness-lab PR #59 brief `hs-f2-mcp-deferred.md`) | (a) on a Server row no MCP member (function in an `mcp__<server>` namespace) is also reachable through `search_tool`/`use_tool` (restricted to `bridge_catalog` when the line carries one) or as a top-level function `<server>__<tool>` / `mcp__<server>__<tool>` (brief :46-48, :100). (b) `defer_loading` never on a namespace object (brief :42, docs :20). (c) on a `dialect:"codex"` Server row with >=1 MCP member, neither bridge tool is present (brief :47-48); zero members: the bridge stays (:49) | `m22`, `m23`, `m25`, `m26` (`expect ONLY`), `m24` (brief M1; (a)+(c) both fire). fc `bridge_left_in`, `defer_on_namespace`, `member_also_top_level`. Positive traces: `good-u2-f2-codex-namespaces`, `good-u2-f2-non-codex-keeps-bridge` |
| `ReplayStripsResponseOnly` | Unit 3: "minus `created_by`", on every item (oai :32-36) | `replay_created_by`, `strip_discovery_only`, `m1`, `m13` |
| `U3.AllowListKeys` (`allow_list` lines) | Unit 3: "and any other response-only field". Top-level keys come from the measured 200 replay and the input-param schema (FORMAL-ANSWERS §2). Nested `tools[]` pass through verbatim, and `output_schema: null` there is measured | `m15`. The trace `good-u3-allow-list-nested-null` PASSes |
| `U3.ReplayKeysExact` (`allow_list` lines; r3, EL 2026-11-30) | For each replayed `tool_search_call`/`tool_search_output`, keys(replayed) == keys(stored) ∩ allow-list. It is set equality: a missing key fails, and an extra key fails. The allow-lists are pinned to `tool_search.rs:230-231,238-239@1b82c588`. A line may carry `stored` (the stored halves, matched by kind and order). Without it, a server half is compared to the full allow-list, which is the first-party mint shape, and a client half is only bounded by `U3.AllowListKeys` | `m17` (call drops `call_id`), `m18` (output drops `status`), `m19` (stored copy given, `status` lost). All three are `expect ONLY`, so no other rule may fire. Positive trace: `good-u3-stored-keys-exact` |
| `U4.NoRawAfterRemote` (all lines; r4, EL 2026-11-30) | Within one body, no hosted item of either family may come after a `compaction` item before the next user message. A user message after the compaction item opens a new turn, and first-party re-searches there (oai-u2u4 :49-55, n=2), so a fresh pair there is legal. This rule checks one body only. The markers that would place a body in the session (`after_remote`, `after_switch_from`) are deferred, so a body with no compaction item, or with hosted items *before* it, is not judged here. The TLA `NoRawAfterRemote` and the Rust tests cover those | `m20` (`expect ONLY`). Positive trace: `good-u4-research-after-remote`. Two fast-check properties |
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
