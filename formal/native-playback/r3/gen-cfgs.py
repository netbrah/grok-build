#!/usr/bin/env python3
# r3 A cfgs: cfg/AC_<env>_<opt>__<inv>.cfg
import os
opts = ["base", "opt1", "opt2", "opt3"]
envs = {  # FLIP ORDER LOADPASS CRASH ECHO LATE NOTEXT
  "clean":    (1, "h", "repaired", 0, 0, 0, 0),
  "adv":      (1, "h", "repaired", 0, 1, 1, 1),
  "crh_rep":  (1, "h", "repaired", 1, 0, 0, 0),
  "crh_none": (1, "h", "none",     1, 0, 0, 0),
  "crh_ans":  (1, "h", "answered", 1, 0, 0, 0),
  "crk_rep":  (1, "k", "repaired", 1, 0, 0, 0),
  "allh_rep": (1, "h", "repaired", 1, 1, 1, 1),
  "allk_rep": (1, "k", "repaired", 1, 1, 1, 1),
  "allk_ans": (1, "k", "answered", 1, 1, 1, 1),
  "noflip":   (0, "h", "none",     1, 1, 1, 1),
}
safety = ["NoSynthReplay", "NoContAfterOmit", "NoRealAbandoned", "NoRealDropped", "NoRewriteAfterSend",
          "CancelNotStuck", "MixedNotStuck", "ReloadNotStuck", "NormalNotRefused", "MarkerConsistent"]
wits = ["W_NoOmit", "W_NoCont", "W_NoMixed", "W_NoLate", "W_NoReloadSend", "W_NoGap"]
B = lambda b: "TRUE" if b else "FALSE"
os.makedirs("cfg", exist_ok=True); n = 0
for env, (fl, order, lp, cr, ec, la, nt) in envs.items():
  for opt in opts:
    for inv in safety + (wits if env in ("allh_rep", "allk_rep") else []):
      with open(f"cfg/AC_{env}_{opt}__{inv}.cfg", "w") as f:
        f.write(f'CONSTANTS\n  OPTION = "{opt}"\n  FLIP = {B(fl)}\n  ORDER = "{order}"\n  LOADPASS = "{lp}"\n'
                f'  CRASH = {B(cr)}\n  ECHO = {B(ec)}\n  LATE = {B(la)}\n  NOTEXT = {B(nt)}\n  MaxSends = 2\n'
                f'SPECIFICATION Spec\nINVARIANT TypeOK\nINVARIANT {inv}\n')
      n += 1
print(n)
