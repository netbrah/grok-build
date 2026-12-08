#!/usr/bin/env python3
"""EstimateRaise cfgs (kp-bud item B: 9ee26a10 raise_token_estimate_to_history, never lowers;
reseed_total_tokens caps at the pre total_tokens). Writes cfg/ER_*.cfg and estimate-raise-cfgs.txt."""
import os, itertools
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BASE = dict(RAISE='"raise"', CAP='"total"', D1="TRUE", COMPACT="TRUE", W=4, H0=2, MaxHist=8,
            SHRINK="TRUE", COUT=8, MaxTurns=4)
rows = []
def cfg(name, consts, inv):
    c = dict(BASE); c.update(consts)
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION Spec",
            f"INVARIANTS {inv}", "CHECK_DEADLOCK FALSE"]
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for r, cap, d1, cmp_, cout, sh in itertools.product(["none", "raise", "exact"], ["total", "full"],
        ["TRUE", "FALSE"], ["TRUE", "FALSE"], [8, 4], ["TRUE", "FALSE"]):
    n = f"ER_{r}_{cap}_{'d1' if d1 == 'TRUE' else 'reg'}_{'cmp' if cmp_ == 'TRUE' else 'nocmp'}_c{cout}_{'shr' if sh == 'TRUE' else 'grow'}"
    for i in ["TypeOK", "NoOverBudgetSample", "NoRefuseWhileFits", "EstNotBelowHist"]:
        cfg(f"{n}__{i}", dict(RAISE=f'"{r}"', CAP=f'"{cap}"', D1=d1, COMPACT=cmp_, COUT=cout, SHRINK=sh), i)
open("estimate-raise-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
