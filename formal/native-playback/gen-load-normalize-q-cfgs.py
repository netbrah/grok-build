#!/usr/bin/env python3
"""LoadNormalizeQ cfgs (ef8ae584a, c_raw quarantine): OPT c_raw_q x START x AUTH0 x QPRE x QTMP,
plus OPT c_raw (QPRE = QTMP = FALSE) as the LoadNormalize regression. Rows as LoadNormalize plus
NoDropUnquarantined."""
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
for o, qs in [("c_raw", [(0, 0)]), ("c_raw_q", [(0, 0), (1, 0), (0, 1), (1, 1)])]:
    for qp, qt in qs:
        for i0 in ["Lc", "Lr", "Xr"]:
            for a in ["none", "head", "cmp"]:
                base = dict(OPT=f'"{o}"', START=f'"{i0}"', AUTH0=f'"{a}"',
                            QPRE=str(bool(qp)).upper(), QTMP=str(bool(qt)).upper())
                tag = f"LNQ_{o}_qp{qp}_qt{qt}_{i0}_{a}"
                for inv in INVS:
                    cfg(f"{tag}_ext__{inv}", {**base, "EXT": "TRUE", "MaxCrash": 2}, inv=inv)
                cfg(f"{tag}__RewritesLand", {**base, "EXT": "FALSE", "MaxCrash": 1}, prop="RewritesLand")
open("load-normalize-q-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
