#!/usr/bin/env python3
"""SplitImpl cfgs (n15 split, PR #48). Writes cfg/SI_*.cfg and split-impl-cfgs.txt.
Constants are RG_split_u2a's, plus DROP/PLAINNP/LATE/DROPRUN."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BASE = dict(VARIANT='"u2a"', ADMITTED="TRUE", MaxDiverge=1, MaxLand=2, MaxIter=3, MaxRetry=2,
            MaxNative=1, SKEW="FALSE", ACK='"prod"', COST='"fix"', CAT=1, T=1, LOAD="TRUE",
            MaxCrashA=1, RECON='"split"', MaxPrompt=1, MaxReg=2, XC="TRUE", MaxRW=1, RWFAIL="TRUE",
            MaxTrans=1, MaxRF=1, RWKINDS='{"compact", "prune", "pop", "integ"}', AFAIL="FALSE",
            DIV="FALSE", C32='"keep"', TEST='"none"')
VARS = {
    "norecur": dict(DROP='"norecur"', PLAINNP="FALSE", LATE="FALSE", DROPRUN="FALSE"),
    "recur": dict(DROP='"recur"', PLAINNP="FALSE", LATE="FALSE", DROPRUN="FALSE", MaxRW=2),
    "droprun": dict(DROP='"norecur"', PLAINNP="FALSE", LATE="FALSE", DROPRUN="TRUE"),
    "recurdroprun": dict(DROP='"recur"', PLAINNP="FALSE", LATE="FALSE", DROPRUN="TRUE", MaxRW=2),
    "plainnp": dict(DROP='"norecur"', PLAINNP="TRUE", LATE="FALSE", DROPRUN="FALSE"),
    "late": dict(DROP='"norecur"', PLAINNP="FALSE", LATE="TRUE", DROPRUN="FALSE"),
}
SAFE = ["MemChatAgreeQR", "MemChatAgreeF", "NoSilentRevert", "NoLostMemoryItem", "RegSound", "NoHiddenRewrite"]
LIVE = ["PendClears", "RegistrationLive"]
rows = []
def cfg(name, consts, inv=None, prop=None):
    c = dict(BASE); c.update(consts)
    if prop:
        c["MaxCrashA"] = 0
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION SpecS"]
    body += [f"INVARIANTS {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for v, consts in VARS.items():
    for i in SAFE:
        cfg(f"SI_{v}__{i}", consts, inv=i)
    for p in LIVE:
        cfg(f"SI_{v}__{p}", consts, prop=p)
    cfg(f"SI_{v}__W_Dropped", consts, inv="W_Dropped")
cfg("SI_recur__W_Recur", VARS["recur"], inv="W_Recur")
open("split-impl-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
