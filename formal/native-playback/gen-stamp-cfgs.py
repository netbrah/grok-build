#!/usr/bin/env python3
"""BlobStamp cfgs (grok-build#46 stamp table vs BlobDurable safe). Writes cfg/BS_*.cfg and prints the list."""
import os
BASE = dict(NB=2, NC=3, MaxCrash=1, MaxFail=1, MaxExt=2, MaxTick=1, MaxReopen=1)
SAFE = "TypeOK NoAckNonDurable NoAckForeign"
NOEXT = "TypeOK NoAckNonDurable NoAckForeign AckedDurable EntrySound"
rows = []
def row(name, stamp, grain, extw, reopen, mut, inv, **kw):
    c = dict(BASE); c.update(kw)
    rows.append((name, dict(STAMP=stamp, GRAIN=grain, EXTW=extw, REOPEN=reopen, MUT=mut), c, inv))
# (1) prod b1bac6cc and the fd fix vs base, outside writer between commits
for st in ["off", "path", "fd", "nonunix"]:
    for gr in ["fine", "coarse"]:
        row(f"BS_{st}_{gr}_between__SAFE", st, gr, "between", "keep", "none", SAFE)
# (2) no outside writer: crash/fail only (BlobDurable safe-equivalent)
for st in ["off", "path", "fd", "nonunix"]:
    for gr in ["fine", "coarse"]:
        row(f"BS_{st}_{gr}_noext__SAFE", st, gr, "between", "keep", "none", NOEXT, MaxExt=0)
row("BS_path_coarse_noext_c2__SAFE", "path", "coarse", "between", "keep", "none", NOEXT, MaxExt=0, MaxCrash=2, MaxFail=2, MaxTick=2)
# (3) B2: outside writer only while this process has the session closed
for st in ["path", "fd", "nonunix"]:
    for gr in ["fine", "coarse"]:
        for ro in ["keep", "forget"]:
            row(f"BS_{st}_{gr}_closed_{ro}__SAFE", st, gr, "closed", ro, "none", SAFE)
# (4) mutants
row("BS_m_early_path_fine_noext__SAFE", "path", "fine", "between", "keep", "m_early", NOEXT, MaxExt=0)
row("BS_m_early_path_fine_noext__NoAck", "path", "fine", "between", "keep", "m_early", "TypeOK NoAckNonDurable", MaxExt=0)
row("BS_m_early_fd_fine_noext__SAFE", "fd", "fine", "between", "keep", "m_early", NOEXT, MaxExt=0)
row("BS_m_nocheck_fd_fine_between__SAFE", "fd", "fine", "between", "keep", "m_nocheck", SAFE)
row("BS_m_nocheck_fd_fine_noext__SAFE", "fd", "fine", "between", "keep", "m_nocheck", NOEXT, MaxExt=0)
row("BS_m_noforget_fd_fine_between__SAFE", "fd", "fine", "between", "keep", "m_noforget", SAFE)
row("BS_m_noforget_fd_coarse_noext__SAFE", "fd", "coarse", "between", "keep", "m_noforget", NOEXT, MaxExt=0)
row("BS_m_persist_fd_fine_closed_forget__SAFE", "fd", "fine", "closed", "forget", "m_persist", SAFE)
row("BS_m_persist_fd_coarse_closed_forget__SAFE", "fd", "coarse", "closed", "forget", "m_persist", SAFE)
row("BS_m_persist_fd_fine_closed_keep__SAFE", "fd", "fine", "closed", "keep", "m_persist", SAFE)
row("BS_m_persist_fd_fine_between__SAFE", "fd", "fine", "between", "keep", "m_persist", SAFE)
row("BS_m_persist_fd_coarse_noext__SAFE", "fd", "coarse", "between", "keep", "m_persist", NOEXT, MaxExt=0)
# (4b) integrity alone (NoAckNonDurable is listed first in SAFE and fires first on a same-stamp rewrite)
for st, gr in [("off", "coarse"), ("off", "fine"), ("path", "coarse"), ("fd", "coarse"), ("fd", "fine"), ("nonunix", "fine")]:
    row(f"BS_{st}_{gr}_between__NoAckForeign", st, gr, "between", "keep", "none", "TypeOK NoAckForeign")
row("BS_fd_coarse_closed_forget__NoAckForeign", "fd", "coarse", "closed", "forget", "none", "TypeOK NoAckForeign")
# (5) witnesses
row("BS_fd_fine_between__W_NoSkip", "fd", "fine", "between", "keep", "none", "W_NoSkip")
row("BS_fd_fine_noext__W_NoCrashAfterSkipAck", "fd", "fine", "between", "keep", "none", "W_NoCrashAfterSkipAck", MaxExt=0)
row("BS_off_fine_between__W_NoSkip", "off", "fine", "between", "keep", "none", "W_NoSkip")
os.makedirs("cfg", exist_ok=True)
for name, s, c, inv in rows:
    with open(f"cfg/{name}.cfg", "w") as f:
        f.write("CONSTANTS\n")
        for k, v in s.items(): f.write(f'  {k} = "{v}"\n')
        for k, v in c.items(): f.write(f"  {k} = {v}\n")
        f.write(f"INIT Init\nNEXT Next\nINVARIANTS {inv}\nCHECK_DEADLOCK FALSE\n")
    print(name)
