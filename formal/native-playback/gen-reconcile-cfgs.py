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

def k(v, recon, admitted=True, skew=False, crash="1", prompt="1", reg="2", cost='"fix"'):
    return dict(VARIANT=f'"{v}"', ADMITTED="TRUE" if admitted else "FALSE", MaxDiverge="1",
                MaxLand="2", MaxIter="3", MaxRetry="2", MaxNative="1",
                SKEW="TRUE" if skew else "FALSE", ACK='"prod"', COST=cost, CAT="1", T="1",
                LOAD="TRUE", MaxCrashA=crash, RECON=f'"{recon}"', MaxPrompt=prompt, MaxReg=reg)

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
    write(f"RC_today_{v}__W_Moved", k(v, "today"), ("W_Moved",))
    for m, inv in (("m_clearlanded", "MemChatAgree"), ("m_divadopt", "NoLostMemoryItem"),
                   ("m_redrive", "NoLostMemoryItem"), ("m_noclear", "W_Wedge"),
                   ("m_dropatrefusal", "MemChatAgree")):
        write(f"RC_{m.replace('_', '')}_{v}__{inv}", k(v, m, crash="0"), (inv,))
    write(f"RC_mnoclear_{v}__PendClears", k(v, "m_noclear", crash="0"), (), ("PendClears",))
    write(f"RC_mredrive_{v}__PendClears", k(v, "m_redrive", crash="0"), (), ("PendClears",))

open(os.path.join(HERE, "reconcile-cfgs.txt"), "w").write("\n".join(names) + "\n")
print(len(names), "cfgs")
