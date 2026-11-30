# Grok verification map

Use this index to select one user journey and its proof, not to launch the entire map. All recipes inherit `SKILL` and `VERIFY` from [Launch](../SKILL.md); use a unique `NAME` and matching `RUN` for each fixture/profile. Run doctor before driving and cleanup afterward, including failed attempts. Evidence stays outside Git.

## Baseline preconditions

- Installed `grok` at the pinned revision; Python 3.11+; proxy key supplied as an environment variable, never an argument or copied value.
- Provisioned CA bundle and read-only operator config. Mac defaults are documented in the skill; fleet agents supply their own paths through the documented overrides.
- Owned temp HOME/GROK_HOME/cwd outside Git. Never drive the operator's running session or leader.
- One inert MCP fixture only: `refprobe` or the 300-tool `fleet`, selected at init. No real fleet service mutations are performed.
- Existing ACP `run.py` selected explicitly or discovered in the documented sibling/checkout. The nine-case set needs the correct external case tree, not merely a matching source checkout.

## Driving and proof conventions

- Require action, returned state/result, exit/stop status and paired wire evidence. A declared tool is not an executed tool; a successful auxiliary call is not a successful user turn.
- Read `evidence.json.primary_requests` and `actions.json`; exclude title/recap/dashboard calls even when they share the model and transcript. Keep their outcomes separately.
- A missing precondition or unobserved interleave is a failed/incomplete journey, not a weakened assertion or a substitute mock.
- These recipes package user commands that ran in the prior campaign drivers. The newly generated wrappers are freshly exercised only where [PROOF.md](../PROOF.md) says so. Prior live results are not promoted into fresh helper/fleet coverage.

## Features

| Feature | Entry / fixture | Observable proof |
|---|---|---|
| [Messages native search](native-messages.md) | ACP or headless + `-c`; fleet | Server BM25, paired native response, two fresh calls/reuse; first-attempt 200 after observed interleaving |
| [Responses native search](native-responses.md) | ACP; refprobe | Client `tool_search`, actual call/output replay and fixture result |
| [Gemini backend and code execution](gemini-code-execution.md) | ACP; refprobe or none | Three turns, execution/replay, arithmetic and clean Opus switch |
| [Compaction](compaction.md) | ACP `/compact`; refprobe | Local 8192 fallback or remote-v2 trigger/output, preserved surface and fresh follow-up |
| [Model switch](model-switch.md) | ACP `session/set_model`; refprobe | New row actually answers using preserved user history |
| [Baked catalogue](baked-catalogue.md) | `grok models` and ACP; refprobe | Eleven IDs, folded aliases, real window menus and Gemini `codeExecution` |
| [Nine-case regression](redteam-regression.md) | Existing `run.py`; bundled refprobe path adapter | Exactly nine independent case verdicts, binary pin and complete report |
