#!/usr/bin/env python3
"""BudgetSample cfgs (n15 split, PR #48). Writes cfg/BU_*.cfg and budget-cfgs.txt."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
rows = []
def cfg(name, design, inv=None, prop=None, turns=2, slow=1, pmax=2):
    body = [f"SPECIFICATION {'FairSpec' if prop else 'Spec'}", f'CONSTANTS DESIGN = "{design}"',
            "          W = 4", "          THR = 3", f"          MaxTurn = {turns}", "          MaxTool = 1",
            f"          MaxSlow = {slow}", f"          PMAX = {pmax}"]
    body += [f"INVARIANT {i}" for i in (inv or [])]
    if prop:
        body.append(f"PROPERTY {prop}")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for d in ("prod", "i", "ii", "ii_sample", "iii"):
    cfg(f"BU_{d}__NoOverBudgetSample", d, ["TypeOK", "NoOverBudgetSample"])
    cfg(f"BU_{d}__NoNeedlessRefuse", d, ["TypeOK", "NoNeedlessRefuse"])
    cfg(f"BU_{d}__SamplesEventually", d, prop="SamplesEventually")
    cfg(f"BU_{d}__W_Refused", d, ["W_Refused"])
    cfg(f"BU_{d}_t3__NoOverBudgetSample", d, ["TypeOK", "NoOverBudgetSample"], turns=3)
    cfg(f"BU_{d}_noslow__NoOverBudgetSample", d, ["TypeOK", "NoOverBudgetSample"], slow=0)
open("budget-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
