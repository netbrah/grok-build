# FOR-8 round 3

- `AbandonedCancel.tla`: item A, kp-port-b cancel. options base/opt1/opt2/opt3 (apex add30) x cancel transition (FLIP), write order (ORDER h|k), load-time pass (LOADPASS), crash/reload, echo/late/no-text adversaries. cfgs from `gen-cfgs.py` (448). receipt `logs/summary-r3A.tsv` (cfg, P/V, generated, distinct, depth, trace length, finished). shortest traces `traces-r3A.txt`.
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel <tag> 'AC_*'` (one cfg at a time behind mem-guard, -Xmx1200m, -workers 1, -deadlock; `SKIPDONE=1` resumes).
- `../spec/CipherSwitchR3.tla`: items C and D. a copy of CipherSwitch.tla@e35c0ef2 (unchanged) with IMPL r2|nmclr|retry, FAILMAX, FKINDS, COMPACT, CFAIL and the unacked bit. cfgs from `gen-cfgs-cd.py` (built from the r2 `../cfg/FC_qa_*` cfgs), runner `run-cd.sh`. receipt `logs/summary-r3CD.tsv`.
- run: `./gen-cfgs-cd.py && ./run-cd.sh CipherSwitchR3 <tag> 'R3_*'`.

## item E: PR #25 @35ee7192 (base c5cb35a7), impl-faithful

- new constants (neutral in every pre-E cfg: INACT FALSE, SWITCHW TRUE, KFAIL FALSE; the 16 `AC_allk_rep_opt3__*` rows re-run identical, `logs/summary-r3Ereg.tsv`):
  - INACT: the cancelled turn's bound build may be Inactive, next send Selected.
  - SWITCHW: `NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE` (persistence.rs:154, default false). false + Inactive cancel = no write and no in-memory flip (mutations.rs:736-739).
  - KFAIL: the queued checkpoint write may fail. memory stays flipped (mutations.rs:775), `native.unavailable` is set at settle (:794-805) and is in-memory only, so in-process Selected sends refuse (`act = "unav"`, ReadNativeHistory Err at actor/mod.rs:532-533) until restart.
- fixed by the PR: OPTION opt3 (native_search_history.rs:863-904, :925-933), FLIP, ORDER k (durable-ordered, see below), LOADPASS repaired (actor/state.rs:230-253, mutations.rs:780-790, called at :183 and actor/mod.rs:1081). CRASH ECHO LATE NOTEXT all on.
- durable order: the h write cannot land before k. both go on one unbounded mpsc (xai-grok-shell session/chat_persistence.rs:82,:115). one consumer loop handles them one at a time (session/persistence.rs:2124). the generation write runs flush_and_sync, then writes with a file+dir fsync and an atomic replace (storage/jsonl/mod.rs:2464+, :2575-2590), before ReplaceChatHistory (:2231) is dequeued. ORDER k is exact, and nothing in the window needs modelling. the one gap left is k failing while h still lands (KFAIL).
- cfgs `AC_pr25_{sel,inact_nw,inact_w,kfail,inact_w_kfail}__<inv>` (85), receipt `logs/summary-r3E.tsv`, traces `traces-r3E.txt` (via `./trace-compact.py`).
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel r3E 'AC_pr25_*'`.
