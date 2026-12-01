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
                f'  INACT = FALSE\n  SWITCHW = TRUE\n  KFAIL = FALSE\n'
                f'SPECIFICATION Spec\nINVARIANT TypeOK\nINVARIANT {inv}\n')
      n += 1
# E: PR #25 @35ee7192 impl-faithful: opt3, FLIP, k before h, rep load pass, full adversary + crash
pr25 = {  # INACT SWITCHW KFAIL
  "sel":       (0, 0, 0),
  "inact_nw":  (1, 0, 0),
  "inact_w":   (1, 1, 0),
  "kfail":     (0, 0, 1),
  "inact_w_kfail": (1, 1, 1),
}
for env, (ia, sw, kf) in pr25.items():
  for inv in safety + wits + ["W_NoUnav"]:
    with open(f"cfg/AC_pr25_{env}__{inv}.cfg", "w") as f:
      f.write(f'CONSTANTS\n  OPTION = "opt3"\n  FLIP = TRUE\n  ORDER = "k"\n  LOADPASS = "repaired"\n'
              f'  CRASH = TRUE\n  ECHO = TRUE\n  LATE = TRUE\n  NOTEXT = TRUE\n  MaxSends = 2\n'
              f'  INACT = {B(ia)}\n  SWITCHW = {B(sw)}\n  KFAIL = {B(kf)}\n'
              f'SPECIFICATION Spec\nINVARIANT TypeOK\nINVARIANT {inv}\n')
    n += 1
print(n)
