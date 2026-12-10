#!/usr/bin/env python3
"""SplitBoot cfgs (HL review H1 on PR #48 @631c0580: bootstrap failure -> plain replace over a
compound authority; fixes (a) and (b)). Writes cfg/SB_*.cfg and split-boot-cfgs.txt.
Constants: SplitIndet's plain_guarded_late_indet with DROP recur, MaxRW 2."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BASE = dict(VARIANT='"u2a"', ADMITTED="TRUE", MaxDiverge=1, MaxLand=2, MaxIter=3, MaxRetry=2,
            MaxNative=1, SKEW="FALSE", ACK='"prod"', COST='"fix"', CAT=1, T=1, LOAD="TRUE",
            MaxCrashA=1, RECON='"split"', MaxPrompt=1, MaxReg=2, XC="TRUE", MaxRW=2, RWFAIL="TRUE",
            MaxTrans=1, MaxRF=1, RWKINDS='{"compact", "prune", "pop", "integ"}', AFAIL="FALSE",
            DIV="FALSE", C32='"keep"', TEST='"none"', DROP='"recur"', PLAINNP="TRUE", LATE="TRUE",
            DROPRUN="FALSE", LATEFIX='"indet"', PLAINFIX='"guarded"', LIVEREOPEN="FALSE",
            BFIX='"none"', MaxBF=1)
SAFE = ["NoPlainOverCompound", "AuthChatAgree", "MemChatAgreeQR", "NoSilentRevert",
        "NoLostMemoryItem", "RegSound", "FailClosedI", "NoHiddenRewriteI", "MemChatAgreeFI"]
rows = []
SM = dict(RWKINDS='{"compact"}', MaxRW=1)
def cfg(name, consts, inv=None, prop=None):
    c = dict(BASE); c.update(consts)
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION SpecB"]
    body += [f"INVARIANTS {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for fx in ["none", "a", "b"]:
    F = dict(BFIX=f'"{fx}"')
    for i in SAFE:
        cfg(f"SB_{fx}__{i}", F, inv=i)
    cfg(f"SB_{fx}__ReloadAgreeI", F, prop="ReloadAgreeI")
    # liveness on the small instance (compaction only, one rewrite): one reload whose bootstrap
    # fails, then reopens under fairness while Indeterminate
    for p in ["RegistrationLive", "RewriteAfterBoot", "BootClears", "IndClears", "PendClears"]:
        cfg(f"SB_{fx}_sm_reopen__{p}", {**F, **SM, "LIVEREOPEN": "TRUE", "MaxCrashA": 2}, prop=p)
    # no reopen after the failed bootstrap
    cfg(f"SB_{fx}_sm_noreopen__RewriteAfterBoot", {**F, **SM}, prop="RewriteAfterBoot")
    for w in ["W_Bf", "W_Pu"]:
        cfg(f"SB_{fx}__{w}", F, inv=w)
# control: no bootstrap failure (SplitIndet behaviour with the code's unavailable-blind settle)
for i in SAFE:
    cfg(f"SB_nobf__{i}", {"MaxBF": 0}, inv=i)
open("split-boot-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
