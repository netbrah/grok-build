# formal/hosted-search: hs-u2..u4 state contracts

Formal layer for the hosted `tool_search` units on `feat/hosted-tool-search`. It is split (c): `.grok/skills/verify-grok` owns the live wire shape, and this folder owns the state invariants and the predicates that a captured body has to satisfy.

Status: **spec-only**. Written from `HOSTED-SEARCH-BRIEF-r1.md` (netbrah/grok-plans `items/ship-gemini-merge/`, `@4f9a73d7`) and the campaign briefs `hs-u2-decl.md`, `hs-u3-replay.md` and `hs-u4-compact.md` (harness-lab `campaigns/hosted-search/briefs/`), against the branch base `f8d726aa`. When this was written, no u1..u4 commit was on the remote. Each unit is checked against the code as it lands.

Why here: `formal/` sits at the top level, beside `scripts/` and `smoke/`. It is not a cargo member, so it touches no crate and cannot conflict with the unit jobs' edits. `.grok/skills/` holds agent instructions, not a model and test tree, and it does not exist at this base.

## Run

```bash
cd formal/hosted-search && npm ci && ./run-all.sh    # all layers, offline, ~20 s
spec/run-all.sh [substring]                           # TLC only; logs in $LOGDIR (/tmp/formal-hosted-search)
node checker/check-trace.mjs <trace.jsonl>            # one captured trace
```

TLC comes from `$TLA2TOOLS` (default `/workspace/harness-lab/tools/tla2tools.jar`, TLC 1.8.0). `spec/expect.tsv` lists each config and its expected outcome: `ok`, or the name of the invariant that must be violated. A violated run reports how far it got and its trace length in place of a full depth.

## Layers

| layer | path | proves |
|---|---|---|
| model | `spec/HostedReplay.tla` (u3), `spec/HostedCompactSwitch.tla` (u4), `spec/MC_*.cfg` | the invariants hold in every reachable state. `b_*` configs show that each mutant breaks its invariant, and `wit_*` configs show that the states the invariants talk about are reachable |
| properties | `test/properties.test.mjs` (fast-check) over `lib/model.mjs` | the same contracts hold on generated histories in a reference encoder written from the spec. Every mutant encoder is caught |
| conformance | `lib/contracts.mjs`, `checker/check-trace.mjs`, `checker/traces/`, `checker/mutants/` | a request-body trace satisfies the contracts. Every mutant trace must FAIL with its named rule |

The reference model is not the Rust code. Once a unit lands, its contracts run on real bodies: the unit's encoded-request test output, or verify-grok captures. Feed them through `check-trace.mjs`.

## Invariants and brief clauses

| invariant (TLA+ / contracts.mjs) | brief clause | mutants that break it |
|---|---|---|
| `U2.ServerBare`, `U2.ExactlyOneDeclaration` | Unit 2: "emit the bare `{"type":"tool_search"}`". With `description`/`parameters`, the live request returns 400 (brief :18) | `m6`, `m12`, fc `server_with_params`, `double_declaration` |
| `U2.DeferLoadingKept` | Unit 2: "keep `defer_loading` on deferred tools" | `m7`, fc `drop_defer_loading` |
| `U2.ByteIdentical`, `U2.OnlyDeclarationDiffers` | Unit 2: "`client` and `off` must stay byte-identical" | `m8`, fc `client_changed` |
| `ReplayStripsResponseOnly` / `U3.ReplayStripsResponseOnly` | Unit 3: "replay them verbatim minus `created_by`" (live 400 #1, brief :20). It covers every item: `created_by` also returns 400 on `tool_search_output` and `function_call` (harness-lab `swarm/hosted-search-impl/HANDOFF-oai-harness.md:32-36@0382e12`) | `replay_created_by`, `strip_discovery_only`, `m1`, `m13` |
| `NamespaceKept` / `U3.NamespaceKept` | Unit 3: "keep `namespace` on the following `function_call`" (live 400 #2, brief :21; F7). The provider model returns `400ns` only while the loading output is in the request (`HANDOFF-oai-harness.md:42-44@0382e12`) | `drop_namespace_ingest`, `drop_namespace_replay`, `m2` |
| `PairingKept` / `U3.PairingKept` | Unit 3: "keep pairing intact". A null `call_id` pairs by position, call then output, from the same response. Each function_call has exactly one output after it, and the discovery that loaded it comes first | `drop_output_ingest`, `skip_server_replay`, `reorder_replay`, `m3`, `m4`, `m11` |
| `NoClientAnswerForServer` | Unit 3: "no client answer for server items" | `client_answer`, `m5` |
| `NoLive400` | composite: no replay hits either measured 400 | `replay_created_by` → `400cb`, `drop_namespace_*` → `400ns` |
| `NoMixedSend` / `U4.NoMixedSend` | Unit 4: "on a wire switch, project them away … the same way other hosted items are", both directions | `project_one_direction`, `today_no_arm`, `m9`, `m10` |
| `SurvivesCompaction` / `U4.SurvivesCompaction` | Unit 4: "hosted items must survive F10's compaction path" | `compact_drops_hosted` |
| `PairingKept` (u4: on history and on sends) | Units 3 and 4: pairing through projection and compaction | `project_half_pair`, `project_drops_call_keeps_output`, `cut_anywhere` |
| `NamespaceBacked` (**open, not a clause**) | after R→M→R, a namespaced `function_call` has lost the `tool_search_output` that loaded it. The brief is silent. Measured so far: dropping the namespace together with the search items returns 200, and a wrong namespace value returns 200 (`HANDOFF-oai-harness.md:43-44@0382e12`). Keeping the namespace with no search items is not measured | expected violated: `MC_u4_q_NamespaceBacked` |

## Modelling choices to confirm

- "Pairing" for null `call_id` means strict adjacency, call then output. That is the captured order (output_index 1 then 2). It is a choice, not a brief clause.
- The provider model encodes only the two measured 400s. It does not assume that an unpaired or reordered replay returns 400: `MC_u3_b_drop_output_ingest_400` shows `NoLive400` still holds there, so `PairingKept` is the only guard.
- "Both directions" means R→M drops the Responses-hosted pair, and M→R drops the Messages-hosted `server_tool_use`/`tool_search_tool_result`. This follows the Gemini code-execution precedent at `projection.rs:276-287@f8d726a`.
- Projection is destructive and persisted (`xai-chat-state/src/actor/mutations.rs:770-808@f8d726a`), so switching back never brings dropped items back.
- "Survive compaction" means a hosted item leaves history only through a projection drop. Otherwise it is still in history, or the compactor was sent it. The cut lands on a user-turn boundary.

## Proposed verify-grok capture checks (wire shape; verify-grok owns them)

1. u2: on the same session, a `client` capture and a `server` capture differ only in the `tool_search` entry. The server entry is exactly `{"type":"tool_search"}`, and every deferred tool keeps `defer_loading:true`. Run `u2-pair` lines through `check-trace.mjs`.
2. u2: `off` and `client` bodies are byte-identical to a capture of the base binary (`u2-identity` lines).
3. u3: the turn-2 request replays both server items without `created_by`, keeps them adjacent, and keeps `namespace` on the next `function_call`. It returns 200, and the harness sends no client `tool_search_output`.
4. u4: compaction with hosted items in history keeps them in the compaction request and in the retained tail.
5. u4: Responses→Messages→Responses sends no `tool_search_*` on Messages and no `server_tool_use` on Responses. Record what the third request does with the orphaned namespaced `function_call` (open question `NamespaceBacked`).
