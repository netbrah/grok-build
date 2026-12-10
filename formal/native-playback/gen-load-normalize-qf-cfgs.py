#!/usr/bin/env python3
"""LoadNormalizeQF cfgs (5b3d0d73, 8fd42146 staged quarantine copy): OPT c_raw_q x QFIX x QINIT x
START x AUTH0. QFIX FALSE is the ef8/d65 torn-copy shape (control), TRUE the staged copy."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
INVS = ["NoClobber", "NoDropAtLoad", "RecoverSound", "NoUnguardedUnderCompound", "MemChatAgree", "NoDropUnquarantined"]
rows = []
def cfg(name, c, inv=None, prop=None):
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION Spec"]
    body += [f"INVARIANTS TypeOK {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for qf in [0, 1]:
    for qi in ["none", "other", "torn_a", "torn_b", "nonreg_b"]:
        for i0 in ["Lc", "Lr", "Xr"]:
            for a in ["none", "head", "cmp"]:
                base = dict(OPT='"c_raw_q"', START=f'"{i0}"', AUTH0=f'"{a}"', QPRE="FALSE",
                            QTMP="FALSE", QFIX=str(bool(qf)).upper(), QINIT=f'"{qi}"')
                tag = f"LNQF_qf{qf}_{qi}_{i0}_{a}"
                for inv in INVS:
                    cfg(f"{tag}_ext__{inv}", {**base, "EXT": "TRUE", "MaxCrash": 2}, inv=inv)
                for mc in [1, 2]:
                    cfg(f"{tag}_mc{mc}__RewritesLand", {**base, "EXT": "FALSE", "MaxCrash": mc}, prop="RewritesLand")
                cfg(f"{tag}_mc2__QuarantineSettles", {**base, "EXT": "FALSE", "MaxCrash": 2}, prop="QuarantineSettles")
open("load-normalize-qf-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
