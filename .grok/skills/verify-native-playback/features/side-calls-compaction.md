# Side calls with compaction

A user asks a side question or compacts a session while a model switch is pending. Those requests must not consume or rewrite the parent native state prematurely.

## Sub-features

- C7 side-call projection is not built. It must exercise `/btw` and title refresh during a pending switch.
- C8 is not built. It must exercise local and remote-v2 `/compact`, successful continuation, pending-work refusal, and failure preservation.

## How to get to it (user point of view)

During a live turn with a pending model switch, issue `/btw`. After a completed native prefix, issue `/compact` and continue. Repeat with LivePending work to check refusal rather than destructive compaction.

## Driving it with the runner

Preconditions: an activated Selected candidate, a pending switch, an observed completed native prefix, a separate pending-work case, and authorized compaction calls.

- Run `python3 -B "$SKILL/scripts/verify.py" --checks C7,C8 --source-commit 6cbd7e04 --budget-id U1 --label side-compact`. U1 reports INCONCLUSIVE and makes no live calls.
- The later journey must capture each request's role, parent snapshots, compaction input/output, raw user tail, and subsequent primary request.
- Preserve the store and marker after a refused or failed compaction. A documented Selected refusal is not a usable side-call pass.

## Gotchas

- Title, retry, and compaction POSTs count against the unit cap.
- A successful HTTP request does not prove request-local projection or parent-state preservation.
- U1 does not check compaction output provenance, failure windows, or the next native continuation.
