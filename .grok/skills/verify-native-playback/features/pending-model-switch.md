# Pending model switch

A user changes the model while a turn is live. The first later primary request must use the latest target and consume the pending projection only after a settled write.

## Sub-features

- C7 is not built. It must change the target twice during a real live turn, then inspect projection and persistence.
- U1 preserves `pending_switch_projection` files when present. It does not assert their lifecycle.

## How to get to it (user point of view)

Start a tool turn in Grok. Use the model picker or ACP `session/set_model` while that turn is active. Choose another target before the turn settles, then send a new prompt.

## Driving it with the runner

Preconditions: an activated Selected candidate, two intended target rows, a live-turn barrier, and a proxy budget for both models.

- Run `python3 -B "$SKILL/scripts/verify.py" --checks C7 --source-commit 6cbd7e04 --budget-id U1 --label switch`. U1 reports INCONCLUSIVE and makes no live calls.
- The later journey must use the redteam ACP single reader with `prompt_send`, mid-turn model changes, and `prompt_collect`.
- It must retain the pending marker, latest target, domain-correct replay bytes, and persistence outcome before claiming success.

## Gotchas

- An idle model switch is not this journey.
- A successful set-model RPC does not establish correct replay or marker clearance.
- U1 does not check latest-target selection, write acknowledgment, or foreign protected artifacts.
