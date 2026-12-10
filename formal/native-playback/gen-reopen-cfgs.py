#!/usr/bin/env python3
"""BlobReopen cfgs (grok-build#46 8797ed84 first commit after open). Writes cfg/BR_*.cfg and prints the list."""
import os
BASE = dict(NB=3, NC=3, MaxCrash=1, MaxExt=1, MaxReopen=1, MaxFail=1, KR=0)
SAFE = "TypeOK NoAckNonDurable NoAckForeign"
NOEXT = SAFE + " AckedDurable EntrySound"
DESIGNS = ["prod", "open", "lazy_gate", "lazy_nogate", "seed", "seed_exist", "barrier_fs", "barrier_dir", "epoch"]
rows = []
def row(name, d, dironce, grain, plat, extw, crash, inv, openfail="fallback", **kw):
    c = dict(BASE); c.update(kw)
    rows.append((name, dict(DESIGN=d, GRAIN=grain, PLAT=plat, EXTW=extw, CRASH=crash, OPENFAIL=openfail),
                 dict(DIRONCE="TRUE" if dironce else "FALSE"), c, inv))
for d in DESIGNS:
    for dio in [False, True]:
        p = f"BR_{d}{'_d1' if dio else ''}"
        # A1 strict (no outside writer): coarse grain, each crash kind
        for cr in ["both", "proc", "power"]:
            row(f"{p}_noext_{cr}__SAFE", d, dio, "coarse", "unix", "none", cr, NOEXT)
        # non-unix: forgeable stamp with reuse (b1bac6cc) and no reuse (8797ed84)
        for pl in ["nonunix", "nonunix_off"]:
            row(f"{p}_{pl}_noext__SAFE", d, dio, "coarse", pl, "none", "both", NOEXT)
            row(f"{p}_{pl}_closed__SAFE", d, dio, "fine", pl, "closed", "both", SAFE)
        # outside writer only while closed (B2), each grain and crash kind
        for gr in ["fine", "coarse"]:
            for cr in ["proc", "power"]:
                row(f"{p}_{gr}_closed_{cr}__SAFE", d, dio, gr, "unix", "closed", cr, SAFE)
        # outside writer between commits too (not A1)
        for gr in ["fine", "coarse"]:
            row(f"{p}_{gr}_open__SAFE", d, dio, gr, "unix", "open", "both", SAFE)
        # ack-window cost and progress
        # normal path (no barrier failure, no open timeout)
        row(f"{p}_noext__NoRetainedSyncInWindow", d, dio, "fine", "unix", "none", "both", "NoRetainedSyncInWindow", MaxFail=0)
        if d in ("open", "lazy_gate"):   # an open timeout, then the fallback commit
            row(f"{p}_noext_fail__NoRetainedSyncInWindow", d, dio, "fine", "unix", "none", "both", "NoRetainedSyncInWindow")
        row(f"{p}_noext__W_AckAfterReopen", d, dio, "fine", "unix", "none", "both", "W_AckAfterReopen")
# open re-establish that refuses instead of falling back
for d in ["open", "lazy_gate"]:
    for dio in [False, True]:
        p = f"BR_{d}{'_d1' if dio else ''}_refuse"
        row(f"{p}_coarse_closed_proc__SAFE", d, dio, "coarse", "unix", "closed", "proc", SAFE, "refuse")
        row(f"{p}_noext__NoRetainedSyncInWindow", d, dio, "fine", "unix", "none", "both", "NoRetainedSyncInWindow", "refuse")
        row(f"{p}_noext__W_AckAfterReopen", d, dio, "fine", "unix", "none", "both", "W_AckAfterReopen", "refuse")
# exact retained-sync maxima in one window (prod): FS per retained dep, or 1 + one dir sync
for dio, k in [(False, 6), (True, 4)]:
    row(f"BR_prod{'_d1' if dio else ''}_noext__RetainedSyncLE{k-1}", "prod", dio, "fine", "unix", "none", "both", "RetainedSyncLE", KR=k - 1)
    row(f"BR_prod{'_d1' if dio else ''}_noext__RetainedSyncLE{k}", "prod", dio, "fine", "unix", "none", "both", "RetainedSyncLE", KR=k)
# deeper bounds for the survivors
for d in ["open", "barrier_fs", "lazy_gate"]:
    for dio in [False, True]:
        row(f"BR_{d}{'_d1' if dio else ''}_coarse_closed_c2__SAFE", d, dio, "coarse", "unix", "closed", "both", SAFE, NB=2, MaxCrash=2, MaxExt=2)
os.makedirs("cfg", exist_ok=True)
for name, s, b, c, inv in rows:
    with open(f"cfg/{name}.cfg", "w") as f:
        f.write("CONSTANTS\n")
        for k, v in s.items(): f.write(f'  {k} = "{v}"\n')
        for k, v in b.items(): f.write(f"  {k} = {v}\n")
        for k, v in c.items(): f.write(f"  {k} = {v}\n")
        f.write(f"INIT Init\nNEXT Next\nINVARIANTS {inv}\nCHECK_DEADLOCK FALSE\n")
    print(name)
