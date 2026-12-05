# Cancellation and resume

A user cancels a live tool turn, sends a fresh prompt, and resumes the saved session. Native pending work must follow the approved abandonment and late-result policy.

## Sub-features

- C3 is not built. It must run the targeted cancellation, abandonment, duplicate-repair, and reload units.
- C6 is not built. It must observe LivePending at an inert tool barrier, call real `session/cancel`, continue, and reload from disk.
- U1 copies native and pending-switch files when they exist. Copying files does not verify these transitions.

## How to get to it (user point of view)

Start an inert tool request in Grok. Cancel while the tool is waiting. Send a fresh prompt, leave the session, and resume its saved ID with the CLI or ACP `session/load`.

## Driving it with the runner

Preconditions: an activated Selected candidate, an observed pending group, an inert tool barrier, and the operator's Q4/Q5 late-result policy.

- Run `python3 -B "$SKILL/scripts/verify.py" --checks C3,C6 --source-commit 6cbd7e04 --budget-id U1 --label cancellation`. U1 reports INCONCLUSIVE and makes no live calls.
- Do not treat C10's two-turn search controls as a cancellation or resume check.
- The later journey must capture cancel/load RPCs, before and after native state, result provenance, and the next permitted primary request.

## Gotchas

- Killing a process is not `session/cancel`.
- A prompt that never reaches LivePending is INCONCLUSIVE.
- Late-result acceptance must follow the signed policy, not a verifier's guess.
- U1 does not prove abandonment, duplicate repair, synthetic-result exclusion, or durable reload identity.
