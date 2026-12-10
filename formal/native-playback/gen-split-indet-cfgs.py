#!/usr/bin/env python3
"""SplitIndet cfgs (HL's LATE -> Indeterminate and guarded plain replace rulings, PR #48).
Writes cfg/SX_*.cfg and split-indet-cfgs.txt. Constants are SplitImpl's (RG_split_u2a's)."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BASE = dict(VARIANT='"u2a"', ADMITTED="TRUE", MaxDiverge=1, MaxLand=2, MaxIter=3, MaxRetry=2,
            MaxNative=1, SKEW="FALSE", ACK='"prod"', COST='"fix"', CAT=1, T=1, LOAD="TRUE",
            MaxCrashA=1, RECON='"split"', MaxPrompt=1, MaxReg=2, XC="TRUE", MaxRW=1, RWFAIL="TRUE",
            MaxTrans=1, MaxRF=1, RWKINDS='{"compact", "prune", "pop", "integ"}', AFAIL="FALSE",
            DIV="FALSE", C32='"keep"', TEST='"none"', DROP='"norecur"', PLAINNP="FALSE", LATE="FALSE",
            DROPRUN="FALSE", LATEFIX='"none"', PLAINFIX='"none"', LIVEREOPEN="FALSE")
VARS = {
    "late_indet": dict(LATE="TRUE", LATEFIX='"indet"'),
    "plain_guarded": dict(PLAINNP="TRUE", PLAINFIX='"guarded"'),
    "plain_guarded_late_indet": dict(PLAINNP="TRUE", PLAINFIX='"guarded"', LATE="TRUE", LATEFIX='"indet"'),
    "all_recur_droprun": dict(PLAINNP="TRUE", PLAINFIX='"guarded"', LATE="TRUE", LATEFIX='"indet"',
                              DROP='"recur"', MaxRW=2, DROPRUN="TRUE"),
    "plain_guarded_late_none": dict(PLAINNP="TRUE", PLAINFIX='"guarded"', LATE="TRUE"),   # control
}
SAFE = ["MemChatAgreeQR", "NoSilentRevert", "NoLostMemoryItem", "RegSound", "FailClosedI",
        "NoHiddenRewriteI", "MemChatAgreeFI", "NoHiddenRewrite", "MemChatAgreeF"]
rows = []
def cfg(name, consts, inv=None, prop=None, **kw):
    c = dict(BASE); c.update(consts); c.update(kw)
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION SpecI"]
    body += [f"INVARIANTS {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for v, consts in VARS.items():
    for i in SAFE:
        cfg(f"SX_{v}__{i}", consts, inv=i)
    cfg(f"SX_{v}__ReloadAgreeI", consts, prop="ReloadAgreeI")
    cfg(f"SX_{v}__W_Indet", consts, inv="W_Indet")
    # liveness with no reload (MaxCrashA 0): Indeterminate wedges registration
    for p in ["PendClears", "RegistrationLive", "IndClears"]:
        cfg(f"SX_{v}__{p}", consts, prop=p, MaxCrashA=0)
    # liveness with an eventual reopen (one reload allowed, taken under fairness while flagged)
    for p in ["RegistrationLive", "IndClears", "PendClears"]:
        cfg(f"SX_{v}_reopen__{p}", consts, prop=p, MaxCrashA=1, LIVEREOPEN="TRUE")
# two rewrites (recur) can each end Indeterminate: one reopen per occurrence
for p in ["RegistrationLive", "IndClears", "PendClears"]:
    cfg(f"SX_all_recur_droprun_reopen2__{p}", VARS["all_recur_droprun"], prop=p, MaxCrashA=2, LIVEREOPEN="TRUE")
open("split-indet-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
