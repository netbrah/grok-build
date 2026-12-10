#!/usr/bin/env python3
"""CompactDiscovery cfgs (kp-bud item A: compaction drops Discovery items the checkpoint
decision still keeps; #49 @3366b6ce, RED 86979abb). Writes cfg/CD_*.cfg and compact-discovery-cfgs.txt."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BASE = dict(FIX='"as_is"', N=2, DSIZE=1, W=3, MaxOther=3, MaxTurns=4, MaxCrash=1, PEND="TRUE", GROW=2)
BIG = dict(N=3, W=4, MaxOther=4, MaxTurns=5)
FIXES = ["as_is", "keep", "rederive", "late", "hybrid"]
SAFE = ["TypeOK", "NoInvalidHistory", "PendingKept", "NoNeedlessRefuse"]
rows = []
def cfg(name, consts, inv=None, prop=None):
    c = dict(BASE); c.update(consts)
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION Spec"]
    body += [f"INVARIANTS {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for f in FIXES:
    F = dict(FIX=f'"{f}"')
    for i in SAFE:
        cfg(f"CD_{f}__{i}", F, inv=i)
        cfg(f"CD_{f}_big__{i}", {**F, **BIG}, inv=i)
    # Discovery items heavier than the window's slack: a kept item can force a refusal
    cfg(f"CD_{f}_d2__NoNeedlessRefuse", {**F, "DSIZE": 2}, inv="NoNeedlessRefuse")
    cfg(f"CD_{f}_nopend__PendingKept", {**F, "PEND": "FALSE"}, inv="PendingKept")
    for p in ["TurnCompletes", "TurnSamples"]:
        cfg(f"CD_{f}_nocrash__{p}", {**F, "MaxCrash": 0}, prop=p)
        cfg(f"CD_{f}_crash__{p}", {**F, "MaxCrash": 1}, prop=p)
        cfg(f"CD_{f}_d2__{p}", {**F, "MaxCrash": 0, "DSIZE": 2}, prop=p)
open("compact-discovery-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
