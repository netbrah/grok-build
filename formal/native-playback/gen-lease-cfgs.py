#!/usr/bin/env python3
"""LeaseRevoke cfgs (kp-ih, PR #47). Writes cfg/LR_*.cfg and lease-cfgs.txt."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
SAFE = ["TypeOK", "NoUseAfterRevoke", "SingleOwner", "NoLostAck", "ShellAgrees",
        "NoSilentDivergence", "SafeRefuse", "RevokeImpliesTimeout"]
rows = []
def cfg(name, mode, mut, invs=(), prop=None, nl=2, crash=1, reload=1, fair=False):
    body = [f"SPECIFICATION {'FairSpec' if fair else 'Spec'}",
            f'CONSTANTS MODE = "{mode}"', f'          MUT = "{mut}"',
            f"          NL = {nl}", f"          MaxCrash = {crash}", f"          MaxReload = {reload}"]
    body += [f"INVARIANT {i}" for i in invs]
    if prop:
        body.append(f"PROPERTY {prop}")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for mode in ("base", "fix", "safe"):
    cfg(f"LR_{mode}__SAFE", mode, "none", SAFE)
    for i in SAFE[1:]:
        cfg(f"LR_{mode}__{i}", mode, "none", ["TypeOK", i])
    cfg(f"LR_{mode}__WriteResolves", mode, "none", prop="WriteResolves", fair=True)
    for wit in ("W_CommitAfterRevoke", "W_CommitAfterShellTimeout", "W_SlowRevokeCommit", "W_RevokeBeforeReturnCommit"):
        cfg(f"LR_{mode}__{wit}", mode, "none", [wit])
cfg("LR_fix_nl3__SAFE", "fix", "none", SAFE, nl=3)
cfg("LR_safe_nl3__SAFE", "safe", "none", SAFE, nl=3)
for mut in ("CapTrue", "ResIgnoreAuth", "NoReserveGate", "OrdOnly", "AckEarly", "ResIgnoreSticky"):
    cfg(f"LR_fix_m{mut}__SAFE", "fix", mut, SAFE)
    for i in SAFE[1:]:
        cfg(f"LR_fix_m{mut}__{i}", "fix", mut, ["TypeOK", i])
open("lease-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
