#!/usr/bin/env python3
"""EstimateRaise cfgs (kp-bud item B: 9ee26a10 raise_token_estimate_to_history, never lowers;
reseed_total_tokens caps at the pre total_tokens). Writes cfg/ER_*.cfg and estimate-raise-cfgs.txt."""
import os, itertools
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BASE = dict(RAISE='"raise"', CAP='"total"', D1="TRUE", COMPACT="TRUE", W=4, H0=2, MaxHist=8,
            SHRINK="TRUE", COUT=8, MaxTurns=4, OV=0, MaxBump=0, LOW=0)
INVS = ["TypeOK", "NoOverBudgetSample", "NoRefuseWhileFits", "EstNotBelowHist", "EstCoversTrue"]
rows = []
def cfg(name, consts, inv):
    c = dict(BASE); c.update(consts)
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION Spec",
            f"INVARIANTS {inv}", "CHECK_DEADLOCK FALSE"]
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
def nm(r, cap, d1, cmp_, cout, sh, ov=0, bump=0, low=0):
    n = f"ER_{r}_{cap}_{'d1' if d1 == 'TRUE' else 'reg'}_{'cmp' if cmp_ == 'TRUE' else 'nocmp'}_c{cout}_{'shr' if sh == 'TRUE' else 'grow'}"
    return n + (f"_ov{ov}" if ov else "") + (f"_bump{bump}" if bump else "") + (f"_low{low}" if low else "")
# the 9ee26a10 row set (OV 0, no unreconciled growth, LOW 0), now with the delta and both (N-me2) raises
for r, cap, d1, cmp_, cout, sh in itertools.product(["none", "raise", "delta", "both", "exact"], ["total", "full"],
        ["TRUE", "FALSE"], ["TRUE", "FALSE"], [8, 4], ["TRUE", "FALSE"]):
    for i in INVS:
        cfg(f"{nm(r, cap, d1, cmp_, cout, sh)}__{i}", dict(RAISE=f'"{r}"', CAP=f'"{cap}"', D1=d1, COMPACT=cmp_, COUT=cout, SHRINK=sh), i)
# provider overhead in total_tokens (OV 1), unreconciled growth (MaxBump 1), stale-low base (LOW 2)
for (ov, bump, low), r, cap, d1, cmp_, sh in itertools.product(
        [(1, 0, 0), (0, 1, 0), (1, 1, 0), (0, 0, 2), (1, 0, 2), (0, 1, 2)], ["raise", "delta", "both", "exact"],
        ["total", "full"], ["TRUE", "FALSE"], ["TRUE", "FALSE"], ["TRUE", "FALSE"]):
    for i in INVS:
        cfg(f"{nm(r, cap, d1, cmp_, 8, sh, ov, bump, low)}__{i}", dict(RAISE=f'"{r}"', CAP=f'"{cap}"', D1=d1, COMPACT=cmp_, COUT=8, SHRINK=sh, OV=ov, MaxBump=bump, LOW=low), i)
open("estimate-raise-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
