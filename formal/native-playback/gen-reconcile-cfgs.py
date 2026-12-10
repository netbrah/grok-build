#!/usr/bin/env python3
"""cfgs for spec/Reconcile.tla (RC_*). Writes cfg/ and reconcile-cfgs.txt."""
import os
HERE = os.path.dirname(os.path.abspath(__file__))
CFG = os.path.join(HERE, "cfg")
names = []

def write(name, c, invs=(), props=()):
    lines = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()]
    lines += ["SPECIFICATION SpecR"] if props else ["INIT InitR", "NEXT NextR"]
    if invs:
        lines.append("INVARIANTS " + " ".join(invs))
    if props:
        lines.append("PROPERTIES " + " ".join(props))
    lines.append("CHECK_DEADLOCK FALSE")
    open(os.path.join(CFG, name + ".cfg"), "w").write("\n".join(lines) + "\n")
    names.append(name)

def k(v, recon, admitted=True, skew=False, crash="1", prompt="1", reg="2", cost='"fix"', xc=False, rw="0", rwfail=False):
    return dict(VARIANT=f'"{v}"', ADMITTED="TRUE" if admitted else "FALSE", MaxDiverge="1",
                MaxLand="2", MaxIter="3", MaxRetry="2", MaxNative="1",
                SKEW="TRUE" if skew else "FALSE", ACK='"prod"', COST=cost, CAT="1", T="1",
                LOAD="TRUE", MaxCrashA=crash, RECON=f'"{recon}"', MaxPrompt=prompt, MaxReg=reg,
                XC="TRUE" if xc else "FALSE", MaxRW=rw, RWFAIL="TRUE" if rwfail else "FALSE")

OLD = ("TypeOKA", "NoIndetRetry", "MappingSound", "NoLostAck", "MemNotAhead", "MB_C1s", "MB_C2")
for v in ("u2a", "u3a"):
    # identity: RECON=none equals PA_prod_<v>_load__SAFE (COST resync there)
    write(f"RC_none_{v}_load__SAFE", k(v, "none", cost='"resync"'), OLD)
    for r in ("today", "add38", "rebase"):
        write(f"RC_{r}_{v}__OLD", k(v, r), OLD)
        write(f"RC_{r}_{v}_skew__MB_R22", k(v, r, admitted=False, skew=True), ("TypeOKA", "MB_R22"))
        write(f"RC_{r}_{v}__NoLostMemoryItem", k(v, r), ("NoLostMemoryItem",))
        write(f"RC_{r}_{v}__MemChatAgree", k(v, r), ("MemChatAgree",))
        write(f"RC_{r}_{v}__W_Wedge", k(v, r, crash="0"), ("W_Wedge",))
        write(f"RC_{r}_{v}__PendClears", k(v, r, crash="0"), (), ("PendClears",))
        write(f"RC_{r}_{v}__W_CrashAfterLand", k(v, r), ("W_CrashAfterLand",))
    write(f"RC_today_{v}__W_Moved", k(v, "today"), ("W_Moved",))
    for m, inv in (("m_clearlanded", "MemChatAgree"), ("m_divadopt", "NoLostMemoryItem"),
                   ("m_redrive", "NoLostMemoryItem"), ("m_noclear", "W_Wedge"),
                   ("m_dropatrefusal", "MemChatAgree")):
        write(f"RC_{m.replace('_', '')}_{v}__{inv}", k(v, m, crash="0"), (inv,))
    write(f"RC_mnoclear_{v}__PendClears", k(v, "m_noclear", crash="0"), (), ("PendClears",))
    write(f"RC_mredrive_{v}__PendClears", k(v, "m_redrive", crash="0"), (), ("PendClears",))

open(os.path.join(HERE, "reconcile-cfgs.txt"), "w").write("\n".join(names) + "\n")
print(len(names), "cfgs")

# ---- XC_*: crash interleavings (XC=TRUE): late landing then crash, crash in flight, prompt split
names = []
WIT = ("W_CrashLanded", "W_CrashLandedPrompt", "W_CrashRun", "W_PromptLost", "W_WedgeCrash")
for v in ("u2a", "u3a"):
    for r in ("today", "add38", "rebase"):
        K = lambda **kw: k(v, r, xc=True, **kw)
        write(f"XC_{r}_{v}__OLD", K(), OLD)
        write(f"XC_{r}_{v}_skew__MB_R22", K(admitted=False, skew=True), ("TypeOKA", "MB_R22"))
        write(f"XC_{r}_{v}__NoLostMemoryItem", K(), ("NoLostMemoryItem",))
        write(f"XC_{r}_{v}__MemChatAgree", K(), ("MemChatAgree",))
        write(f"XC_{r}_{v}_c2__OLD", K(crash="2"), OLD + ("NoLostMemoryItem", "MemChatAgree"))
        write(f"XC_{r}_{v}_c2__PostCrashAgree", K(crash="2"), ("PostCrashAgree",))
        write(f"XC_{r}_{v}__W_Wedge", K(crash="0"), ("W_Wedge",))
        write(f"XC_{r}_{v}__PendClears", K(crash="0"), (), ("PendClears",))
        for w in WIT:
            write(f"XC_{r}_{v}__{w}", K(), (w,))
open(os.path.join(HERE, "crash-cfgs.txt"), "w").write("\n".join(names) + "\n")
print(len(names), "crash cfgs")

# ---- RW_*: history rewrite (compaction) after a refused turn, XC=TRUE, one rewrite, replace may fail
names = []
RECS = ("today", "add38", "rebase", "rebase_g", "fix", "m_fixclear", "m_fixnoflush", "m_fixnocheck")
WITR = ("W_CompQueued", "W_CompLanded", "W_CompFailed", "W_CompWedge", "W_CompCrash")
for v in ("u2a", "u3a"):
    for r in RECS:
        K = lambda **kw: k(v, r, xc=True, rw="1", rwfail=True, **kw)
        t = r.replace("_", "")
        write(f"RW_{t}_{v}__OLD", K(), OLD)
        write(f"RW_{t}_{v}_skew__MB_R22", K(admitted=False, skew=True), ("TypeOKA", "MB_R22"))
        write(f"RW_{t}_{v}__NoLostMemoryItem", K(), ("NoLostMemoryItem",))
        write(f"RW_{t}_{v}__MemChatAgree", K(), ("MemChatAgree",))
        write(f"RW_{t}_{v}__NoSilentRevert", K(), ("NoSilentRevert",))
        write(f"RW_{t}_{v}_c2__PostCrashAgree", K(crash="2"), ("PostCrashAgree",))
        write(f"RW_{t}_{v}__W_Wedge", K(crash="0"), ("W_Wedge",))
        write(f"RW_{t}_{v}__PendClears", K(crash="0"), (), ("PendClears",))
        if r in ("today", "rebase_g", "fix"):
            for w in WITR:
                write(f"RW_{t}_{v}__{w}", K(crash="1" if w == "W_CompCrash" else "0"), (w,))
open(os.path.join(HERE, "rewrite-cfgs.txt"), "w").write("\n".join(names) + "\n")
print(len(names), "rewrite cfgs")
