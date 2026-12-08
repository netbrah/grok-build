#!/usr/bin/env python3
"""LoadNormalize cfgs (kp-wedge #51 @af20dcb5, the load-normalization refusal and fix options).
Writes cfg/LN_*.cfg and load-normalize-cfgs.txt."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
OPTS = ["bytes", "a_plain", "a_guard", "a_full", "a_lossless", "b_open", "b_open_any", "c_raw", "c_raw_lossless"]
INITS = ["Lc", "Lr", "Xr"]
AUTHS = ["none", "head", "cmp"]
INVS = ["NoClobber", "NoDropAtLoad", "RecoverSound", "NoUnguardedUnderCompound", "MemChatAgree"]
rows = []
def cfg(name, c, inv=None, prop=None):
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION Spec"]
    body += [f"INVARIANTS TypeOK {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for o in OPTS:
    for i0 in INITS:
        for a in AUTHS:
            base = dict(OPT=f'"{o}"', START=f'"{i0}"', AUTH0=f'"{a}"')
            for inv in INVS:
                cfg(f"LN_{o}_{i0}_{a}_ext__{inv}", {**base, "EXT": "TRUE", "MaxCrash": 2}, inv=inv)
            cfg(f"LN_{o}_{i0}_{a}__RewritesLand", {**base, "EXT": "FALSE", "MaxCrash": 1}, prop="RewritesLand")
open("load-normalize-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
