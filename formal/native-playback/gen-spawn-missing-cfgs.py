#!/usr/bin/env python3
"""SpawnMissing cfgs (5b3d0d73, item 1 missing chat file): START x MISS x AUTH x DEL x QMOVE."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
rows = []
for st in ["fresh", "emptyfile", "resume", "resumec"]:
    for mi in ["stale", "empty", "any"]:
        for au in ["none", "head"]:
            for de in [0, 1]:
                for qm in [0, 1]:
                    c = dict(START=f'"{st}"', MISS=f'"{mi}"', AUTH=f'"{au}"', DEL=str(bool(de)).upper(), QMOVE=str(bool(qm)).upper())
                    for chk in ["NoBypass", "NoLoss", "NoResurrect", "FreshLands"]:
                        n = f"SM_{st}_{mi}_{au}_d{de}_q{qm}__{chk}"
                        kind = "PROPERTIES" if chk == "FreshLands" else "INVARIANTS TypeOK"
                        open(f"cfg/{n}.cfg", "w").write("CONSTANTS\n" + "".join(f"  {k} = {v}\n" for k, v in c.items()) + f"SPECIFICATION Spec\n{kind} {chk}\nCHECK_DEADLOCK FALSE\n")
                        rows.append(n)
open("spawn-missing-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
