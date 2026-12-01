# FOR-8 round 3

- `AbandonedCancel.tla`: item A, kp-port-b cancel. options base/opt1/opt2/opt3 (apex add30) x cancel transition (FLIP), write order (ORDER h|k), load-time pass (LOADPASS), crash/reload, echo/late/no-text adversaries. cfgs from `gen-cfgs.py` (448). receipt `logs/summary-r3A.tsv` (cfg, P/V, generated, distinct, depth, trace length, finished). shortest traces `traces-r3A.txt`.
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel <tag> 'AC_*'` (one cfg at a time behind mem-guard, -Xmx1200m, -workers 1, -deadlock; `SKIPDONE=1` resumes).
- `../spec/CipherSwitchR3.tla`: items C and D. a copy of CipherSwitch.tla@e35c0ef2 (unchanged) with IMPL r2|nmclr|retry, FAILMAX, FKINDS, COMPACT, CFAIL and the unacked bit. cfgs from `gen-cfgs-cd.py` (built from the r2 `../cfg/FC_qa_*` cfgs), runner `run-cd.sh`. receipt `logs/summary-r3CD.tsv`.
- run: `./gen-cfgs-cd.py && ./run-cd.sh CipherSwitchR3 <tag> 'R3_*'`.
