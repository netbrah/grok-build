# Grok verification map

Select one feature and an explicit environment profile, not the whole map. Read [Launch](../SKILL.md) and export its public profile variables first. `NAME` is unique and `RUN="$VERIFY_EVIDENCE_ROOT/$NAME"`; profile files own all host, path, model and credential details.

## Baseline preconditions

- Installed binary and read-only config match the chosen profile; Python 3.11+; required key names are present without values printed.
- Proxy environment: use its configured CA/case tree. First-party template: no proxy, no extra CA, adapt paths/pathspecs and upstream compatibility before acknowledging live use.
- Owned HOME/GROK_HOME/cwd/temp outside Git; never drive an operator session or leader. Only inert fixtures are seeded.
- Doctor PASS before live driving; `OFFLINE-PASS` only certifies local checks, not provider reachability or template verification.

## Driving and proof conventions

- Count all forwarded POSTs against the profile budget, including title/recap/dashboard/retry calls. First-party features are capped at two; no silent retry or budget increase.
- Use `evidence.json.primary_requests` and `actions.json` boundaries. Require action, actual result/state, exit/stop status and paired complete wire evidence.
- Missing paths, capabilities, native interleaves or budget are incomplete proof, not a weaker journey or a stand-in success.
- Proxy receipts remain proxy receipts. The first-party headless marker on `gpt-6.1-sol` is recorded in [PROOF.md](../PROOF.md). The other first-party light variants below remain unverified. Protocol smoke is not native-search/compaction parity. `gpt-4.1-mini` is not an eligible smoke row; the catalogue default to switch to is `gpt-6.1-terra`, which was not driven.
- Read [PROOF.md](../PROOF.md) for freshly exercised versus inherited recipes; cleanup never removes evidence.

## Features

| Feature | Full profile / observable proof | First-party light variant |
|---|---|---|
| [Messages search](native-messages.md) | Proxy: server BM25, reuse and interleaved-thinking continuation | Cheap Messages protocol smoke only; native model needs separate adaptation/credit |
| [Responses search](native-responses.md) | Proxy: client search call/output and fixture execution | Cheap Responses protocol smoke only; no native claim on the template row |
| [Gemini code execution](gemini-code-execution.md) | Proxy: three turns, exact replay and clean switch | Unsupported by the two-key template; do not substitute another backend |
| [Compaction](compaction.md) | Proxy: local capped or remote-v2 native-surface proof | Generic upstream local compaction needs an adapted runner/actual artifact; no trigger parity |
| [Model switch](model-switch.md) | Proxy: real switch RPC and recalled user history | One-call `-c -m NEW_MODEL` recall from a completed cheap baseline |
| [Baked catalogue](baked-catalogue.md) | Proxy: eleven rows/windows and baked native declaration | Metadata-only model listing, not eleven-row parity |
| [Nine-case regression](redteam-regression.md) | Proxy: exact roster and nine independent verdicts | One/two cheap protocol calls, never the proxy battery |
