#!/usr/bin/env python3
"""WedgeFix cfgs (PR #48 fix-2 residual: non-compound checkpoint wedge; options A, B, C).
Writes cfg/WF_*.cfg and wedge-fix-cfgs.txt."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
BASE = dict(OPT='"C"', G=4, MaxCrash=1, MaxRW=2, MaxCommit=1, RESURRECT="FALSE", LOSE="FALSE",
            NEWER="FALSE", LIVE="FALSE", MaxReopen=1)
OPTS = ["C", "A_pre", "A_post", "A_post_openfix", "A_pre_partial", "B_anchor", "B_naive", "B_naive_nocas"]
SAFE = ["TypeOK", "MemChatAgreeW", "FailClosedW", "NoLostUpdate"]
rows = []
def cfg(name, consts, inv=None, prop=None):
    c = dict(BASE); c.update(consts)
    body = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in c.items()] + ["SPECIFICATION Spec"]
    body += [f"INVARIANTS {inv}"] if inv else [f"PROPERTIES {prop}"]
    body.append("CHECK_DEADLOCK FALSE")
    open(f"cfg/{name}.cfg", "w").write("\n".join(body) + "\n")
    rows.append(name)
for o in OPTS:
    O = dict(OPT=f'"{o}"')
    # safety with every environment fault
    for i in SAFE:
        cfg(f"WF_{o}_env__{i}", {**O, "RESURRECT": "TRUE", "LOSE": "TRUE", "NEWER": "TRUE", "MaxCrash": 2, "LIVE": "TRUE", "MaxReopen": 1}, inv=i)
    cfg(f"WF_{o}_env__RegSoundW", {**O, "RESURRECT": "TRUE", "LOSE": "TRUE", "NEWER": "TRUE", "MaxCrash": 2, "LIVE": "TRUE", "MaxReopen": 1}, prop="RegSoundW")
    # liveness: a crash anywhere once; LIVE: a reopen is eventually taken while unavailable
    for p in ["RegistrationLiveW", "RewriteCommits"]:
        cfg(f"WF_{o}__{p}", {**O}, prop=p)
        # a reopen is eventually taken while unavailable
        cfg(f"WF_{o}_reopen__{p}", {**O, "LIVE": "TRUE", "MaxReopen": 2}, prop=p)
        # resurrection of the stale copy, then a reopen
        cfg(f"WF_{o}_resurrect__{p}", {**O, "RESURRECT": "TRUE", "LIVE": "TRUE", "MaxReopen": 2}, prop=p)
    for w in ["W_Rewritten", "W_Reg"]:
        cfg(f"WF_{o}__{w}", {**O}, inv=w)
open("wedge-fix-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
