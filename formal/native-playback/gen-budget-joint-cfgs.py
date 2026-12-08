#!/usr/bin/env python3
"""BudgetJoint cfgs (kp-bud, PR #49 cbbccb60): BudgetSample (iii) + ReconcileReg split + SplitIndet.
Writes cfg/BJ_*.cfg and budget-joint-cfgs.txt. SplitIndet constants as SX_all_recur_droprun
(RWKINDS = {"compact"}: compaction is the turn's step; other kinds in the _kinds rows)."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BASE = dict(VARIANT='"u2a"', ADMITTED="TRUE", MaxDiverge=1, MaxLand=2, MaxIter=3, MaxRetry=2,
            MaxNative=1, SKEW="FALSE", ACK='"prod"', COST='"fix"', CAT=1, T=1, LOAD="TRUE",
            MaxCrashA=1, RECON='"split"', MaxPrompt=1, MaxReg=2, XC="TRUE", MaxRW=2, RWFAIL="TRUE",
            MaxTrans=1, MaxRF=1, RWKINDS='{"compact"}', AFAIL="FALSE", DIV="FALSE", C32='"keep"',
            TEST='"none"', DROP='"recur"', PLAINNP="TRUE", LATE="TRUE", DROPRUN="TRUE",
            LATEFIX='"indet"', PLAINFIX='"guarded"', LIVEREOPEN="FALSE",
            DESIGN='"cbb"', SETTLEREC="TRUE", SZB=2, SZA=2, W=1, THR=2, MaxTurn=2, MaxSlow=1,
            WEDGE='"as_is"')
TOK = {"over": dict(SZB=2, SZA=2), "grow": dict(SZB=1, SZA=2), "push": dict(SZB=1, SZA=1)}
CLEAN = dict(LATE="FALSE", DROPRUN="FALSE", RWFAIL="FALSE", MaxSlow=0, MaxTrans=0, MaxRF=0, MaxCrashA=0)
BUD = ["NoOverBudgetSample", "NoNeedlessRefuse"]
SAFE = ["MemChatAgreeQR", "NoSilentRevert", "NoLostMemoryItem", "RegSound", "FailClosedI",
        "NoHiddenRewriteI", "MemChatAgreeFI"]
rows = []
def cfg(name, consts, inv=None, prop=None):
    c = dict(BASE); c.update(consts)
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION SpecJ"]
    body += [f"INVARIANTS {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
D = lambda d: dict(DESIGN=f'"{d}"')
for t, tc in TOK.items():
    # the code: every invariant, the action property, liveness
    for i in BUD + SAFE:
        cfg(f"BJ_cbb_{t}__{i}", {**tc}, inv=i)
    cfg(f"BJ_cbb_{t}__ReloadAgreeI", {**tc}, prop="ReloadAgreeI")
    cfg(f"BJ_cbb_{t}__SamplesEventually", {**tc, "MaxCrashA": 0}, prop="SamplesEventually")
    cfg(f"BJ_cbb_{t}_clean__SamplesEventuallyStrict", {**tc, **CLEAN}, prop="SamplesEventuallyStrict")
    cfg(f"BJ_cbb_{t}_clean__NoNeedlessRefuse", {**tc, **CLEAN}, inv="NoNeedlessRefuse")
    cfg(f"BJ_cbb_{t}_reopen__SamplesEventually", {**tc, "MaxCrashA": 1, "LIVEREOPEN": "TRUE"}, prop="SamplesEventually")
    # the same with item 2's wedge fixed (the plain rewrite moves the checkpoint)
    FX = {"WEDGE": '"fix"'}
    cfg(f"BJ_cbb_{t}_wfix__SamplesEventually", {**tc, **FX, "MaxCrashA": 0}, prop="SamplesEventually")
    cfg(f"BJ_cbb_{t}_wfix_clean__SamplesEventuallyStrict", {**tc, **FX, **CLEAN}, prop="SamplesEventuallyStrict")
    cfg(f"BJ_cbb_{t}_wfix_reopen__SamplesEventually", {**tc, **FX, "MaxCrashA": 1, "LIVEREOPEN": "TRUE"}, prop="SamplesEventually")
    for i in BUD + SAFE:
        cfg(f"BJ_cbb_{t}_wfix__{i}", {**tc, **FX}, inv=i)
    cfg(f"BJ_iii_{t}_wfix_clean__SamplesEventuallyStrict", {**tc, **FX, **CLEAN, **D("iii")}, prop="SamplesEventuallyStrict")
    # design (iii) as BudgetSample modelled it (PreRec at the start of every turn)
    for i in BUD:
        cfg(f"BJ_iii_{t}__{i}", {**tc, **D("iii")}, inv=i)
    cfg(f"BJ_iii_{t}_clean__SamplesEventuallyStrict", {**tc, **CLEAN, **D("iii")}, prop="SamplesEventuallyStrict")
    # mutants
    for m in ["Ma", "Mb", "Mc", "Md", "Me", "prod"]:
        for i in BUD:
            cfg(f"BJ_{m}_{t}__{i}", {**tc, **D(m)}, inv=i)
        cfg(f"BJ_{m}_{t}_clean__NoNeedlessRefuse", {**tc, **CLEAN, **D(m)}, inv="NoNeedlessRefuse")
    # without the settle-time reconcile (SplitIndet's settle): the pre-compaction reconcile alone
    for d in ["cbb", "Ma"]:
        cfg(f"BJ_{d}_{t}_nosettlerec__NoNeedlessRefuse", {**tc, **D(d), "SETTLEREC": "FALSE"}, inv="NoNeedlessRefuse")
        cfg(f"BJ_{d}_{t}_nosettlerec_clean__NoNeedlessRefuse", {**tc, **CLEAN, **D(d), "SETTLEREC": "FALSE"}, inv="NoNeedlessRefuse")
# all rewrite kinds free beside the turn's compaction (prune/pop/integ)
for i in BUD + SAFE:
    cfg(f"BJ_cbb_over_kinds__{i}", {"RWKINDS": '{"compact", "prune", "pop", "integ"}'}, inv=i)
# a storage without acked rewrites: memory-first plain path, the handler answers true unacked
for i in BUD + SAFE:
    cfg(f"BJ_cbb_over_plainff__{i}", {"PLAINFIX": '"none"'}, inv=i)
# witnesses (expected VIOLATED)
for w in ["W_Sampled", "W_Refused", "W_RegRefused"]:
    cfg(f"BJ_cbb_over__{w}", {}, inv=w)
open("budget-joint-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
# _kinds with every invariant in one run (the per-invariant _kinds rows exceed the 900 s lane
# timeout); run alone with more workers: kinds-all-cfgs.txt
rows.clear()
cfg("BJ_cbb_over_kinds__ALL", {"RWKINDS": '{"compact", "prune", "pop", "integ"}'}, inv=" ".join(BUD + SAFE))
open("kinds-all-cfgs.txt", "w").write("\n".join(rows) + "\n")
