#!/usr/bin/env python3
"""cfgs for spec/ReconcileReg.tla (RG_*). Writes cfg/ and reg-cfgs.txt."""
import os
HERE = os.path.dirname(os.path.abspath(__file__))
CFG = os.path.join(HERE, "cfg")
names = []

def write(name, c, invs=(), props=()):
    lines = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()]
    lines += ["SPECIFICATION SpecR2"]
    if invs:
        lines.append("INVARIANTS " + " ".join(invs))
    if props:
        lines.append("PROPERTIES " + " ".join(props))
    lines.append("CHECK_DEADLOCK FALSE")
    open(os.path.join(CFG, name + ".cfg"), "w").write("\n".join(lines) + "\n")
    names.append(name)

KINDS = '{"compact", "prune", "pop", "integ"}'
def k(v, recon, admitted=True, skew=False, crash="1", rfail="1", faults=False, c32="keep",
      test="none"):
    return dict(VARIANT=f'"{v}"', ADMITTED="TRUE" if admitted else "FALSE", MaxDiverge="1",
                MaxLand="2", MaxIter="3", MaxRetry="2", MaxNative="1",
                SKEW="TRUE" if skew else "FALSE", ACK='"prod"', COST='"fix"', CAT="1", T="1",
                LOAD="TRUE", MaxCrashA=crash, RECON=f'"{recon}"', MaxPrompt="1", MaxReg="2",
                XC="TRUE", MaxRW="1", RWFAIL="TRUE", MaxTrans="1", MaxRF=rfail, RWKINDS=KINDS,
                AFAIL="TRUE" if faults else "FALSE", DIV="TRUE" if faults else "FALSE",
                C32=f'"{c32}"', TEST=f'"{test}"')

OLD = ("TypeOKA", "NoIndetRetry", "MappingSound", "NoLostAck", "MemNotAhead", "MB_C1s", "MB_C2")
RECS = ("today", "add38", "rebase_g", "fix_real", "fix_plus", "split",
        "m_split_ckfirst", "m_split_noprune", "m_split_nocas", "m_split_nog3", "m_split_nora")
WIT = ("W_RegOk", "W_RegOkAfterRw", "W_RwCompact", "W_RwPrune", "W_RwPop", "W_RwInteg",
       "W_RefReadChat", "W_RefReadMem", "W_RefReload", "W_RefTimeout", "W_RefRecover",
       "W_NoPendRwWedge", "W_CasStale", "W_CompLandedReg", "W_Wedge", "W_CrashLanded", "W_CrashRun",
       "W_PromptLost", "W_CompLanded", "W_CompFailed", "W_RwFailed")
FWIT = ("W_RefFlush", "W_Diverged", "W_MemOnly")
TESTS = ("trace_a", "trace_b", "c30", "c31", "c32", "c33", "c34", "c36", "rw_failed", "c38",
         "c37", "flush", "adopt_cmp", "pop", "repair")
MAIN = ("today", "rebase_g", "fix_real", "fix_plus", "split")
for v in ("u2a", "u3a"):
    for r in RECS:
        t = r.replace("_", "")
        write(f"RG_{t}_{v}__OLD", k(v, r), OLD)
        write(f"RG_{t}_{v}_skew__MB_R22", k(v, r, admitted=False, skew=True), ("TypeOKA", "MB_R22"))
        for inv in ("NoLostMemoryItem", "MemChatAgree", "MemChatAgreeR", "MemChatAgreeQ", "MemChatAgreeQR", "NoSilentRevert", "RegSound"):
            write(f"RG_{t}_{v}__{inv}", k(v, r), (inv,))
        write(f"RG_{t}_{v}_c2__PostCrashAgreeA", k(v, r, crash="2"), (), ("PostCrashAgreeA",))
        write(f"RG_{t}_{v}__PendClears", k(v, r, crash="0"), (), ("PendClears",))
        write(f"RG_{t}_{v}__RegistrationLive", k(v, r, crash="0"), (), ("RegistrationLive",))
        write(f"RG_{t}_{v}_c1__RegistrationLive", k(v, r), (), ("RegistrationLive",))
        if r in MAIN:
            for w in WIT:
                write(f"RG_{t}_{v}__{w}", k(v, r), (w,))
        # faults: failed append (latch) and an outside chat-file write (c32)
        for c32 in (("keep", "rederive") if "split" in r else ("keep",)):
            f = "f" if c32 == "keep" else "frd"
            for inv in ("MemChatAgreeQR", "NoLostMemoryItem"):
                write(f"RG_{t}_{v}_{f}__{inv}", k(v, r, faults=True, c32=c32), (inv,))
            for prop in ("RegistrationLive", "PendClears"):
                write(f"RG_{t}_{v}_{f}__{prop}", k(v, r, crash="0", faults=True, c32=c32), (), (prop,))
            if r in MAIN:
                for w in FWIT:
                    write(f"RG_{t}_{v}_{f}__{w}", k(v, r, faults=True, c32=c32), (w,))
# rewrite kinds without integ (a dangling call inside the base is not reachable from the push
# path when the base is before): do the non-split designs still fail?
for r in ("today", "add38", "rebase_g", "fix_real", "fix_plus"):
    t = r.replace("_", "")
    c = k("u3a", r); c.update(RWKINDS='{"compact", "prune", "pop"}')
    write(f"RG_{t}_u3a_noi__MemChatAgreeQR", c, ("MemChatAgreeQR",))
    c = k("u3a", r, crash="0"); c.update(RWKINDS='{"compact", "prune", "pop"}')
    for prop in ("RegistrationLive", "PendClears"):
        write(f"RG_{t}_u3a_noi__{prop}", c, (), (prop,))
# EL's n15 tests as scripts (bac24b5a); variant-independent, u3a
for r in ("today", "add38", "rebase_g", "fix_real", "fix_plus", "split"):
    t = r.replace("_", "")
    for test in TESTS:
        for c32 in (("keep", "rederive") if (r == "split" and test == "c32") else ("keep",)):
            tag = test.replace("_", "") + ("rd" if c32 == "rederive" else "")
            c = k("u3a", r, crash="0", rfail="0", faults=True, c32=c32, test=test)
            c.update(MaxTrans="0", MaxPrompt="2")
            invs = ["TestExpect", "W_TestDone"] + (["TestExpectSplit"] if r == "split" else [])
            for inv in invs:
                write(f"RN_{t}_{tag}__{inv}", c, (inv,))
open(os.path.join(HERE, "reg-cfgs.txt"), "w").write("\n".join(names) + "\n")
print(len(names), "reg cfgs")
