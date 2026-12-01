# FOR-8 round 3

- `AbandonedCancel.tla`: item A, kp-port-b cancel. options base/opt1/opt2/opt3 (apex add30) x cancel transition (FLIP), write order (ORDER h|k), load-time pass (LOADPASS), crash/reload, echo/late/no-text adversaries. cfgs from `gen-cfgs.py` (448). receipt `logs/summary-r3A.tsv` (cfg, P/V, generated, distinct, depth, trace length, finished). shortest traces `traces-r3A.txt`.
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel <tag> 'AC_*'` (one cfg at a time behind mem-guard, -Xmx1200m, -workers 1, -deadlock; `SKIPDONE=1` resumes).
