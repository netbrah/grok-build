#!/usr/bin/env python3
"""SpawnInstall cfgs (kp-wedge (c), PR #51 @5db9d189: install_spawned_conversation).
Writes cfg/SI_*.cfg and spawn-install-cfgs.txt.
Rows: SHAPE x AUTH x (FIFO ok, or FIFO unreg/dead x FB) x {clean, env}; env = bootstrap timeout +
snapshot I/O failure; MaxCrash 1 on safety rows, 0 on liveness rows (clean only)."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
import sys
SHAPES = sys.argv[1:] or ["old", "el", "guarded", "gonly", "acked", "idem"]
AUTHS = ["none", "head", "cmp"]
FBS = ["plain", "none", "guarded", "fail"]
INVS = ["MemChatAgree", "NoUnguardedUnderCompound", "NoLostUpdate", "NativeUsable", "NoWedge"]
PROPS = ["SpawnSettles", "ReconcileApplied"]
rows = []
def cfg(name, c, inv=None, prop=None):
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION Spec"]
    body += [f"INVARIANTS TypeOK {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for s in SHAPES:
    for a in AUTHS:
        combos = [("ok", "plain")] + [(f, b) for f in ["unreg", "dead"] for b in FBS]
        for fifo, fb in combos:
            tag = f"SI_{s}_{a}_{fifo}" + ("" if fifo == "ok" else f"_fb{fb}")
            for env, (bf, sf) in [("clean", ("FALSE", "FALSE")), ("env", ("TRUE", "TRUE"))]:
                c = dict(SHAPE=f'"{s}"', FB=f'"{fb}"', AUTH=f'"{a}"', FIFO=f'"{fifo}"',
                         BOOTFAIL=bf, SNAPFAIL=sf, MaxCrash=1)
                for i in INVS:
                    cfg(f"{tag}_{env}__{i}", c, inv=i)
            c = dict(SHAPE=f'"{s}"', FB=f'"{fb}"', AUTH=f'"{a}"', FIFO=f'"{fifo}"',
                     BOOTFAIL="FALSE", SNAPFAIL="FALSE", MaxCrash=0)
            for p in PROPS:
                cfg(f"{tag}_live__{p}", c, prop=p)
open("spawn-install-cfgs.txt" if not sys.argv[1:] else "spawn-install-" + "-".join(sys.argv[1:]) + "-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
