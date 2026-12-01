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
NEUTRAL = '  LQUEUE = FALSE\n  LUNAV = FALSE\n  REGSTAMP = "queued"\n  LATEKEEP = FALSE\n  REGSPLIT = FALSE\n  REGREFUSE = FALSE\n  ENC = "none"\n  SHAPE = "same"\n  DEDUP = "none"\n  LEGACY = FALSE\n  DUPREAL = FALSE\n  COMPGATE = FALSE\n  REDECL = FALSE\n'
os.makedirs("cfg", exist_ok=True); n = 0
for env, (fl, order, lp, cr, ec, la, nt) in envs.items():
  for opt in opts:
    for inv in safety + (wits if env in ("allh_rep", "allk_rep") else []):
      with open(f"cfg/AC_{env}_{opt}__{inv}.cfg", "w") as f:
        f.write(f'CONSTANTS\n  OPTION = "{opt}"\n  FLIP = {B(fl)}\n  ORDER = "{order}"\n  LOADPASS = "{lp}"\n'
                f'  CRASH = {B(cr)}\n  ECHO = {B(ec)}\n  LATE = {B(la)}\n  NOTEXT = {B(nt)}\n  MaxSends = 2\n'
                f'  INACT = FALSE\n  SWITCHW = TRUE\n  KFAIL = FALSE\n'
                f'  BR = "ok"\n  STAMP = "off"\n  MUT = "none"\n  MAXCRASH = 1\n  LATEPOST = TRUE\n'
                f'  LOADSTAMP = "any"\n  LFAIL = FALSE\n  FULLW = FALSE\n  COMPACTDROP = FALSE\n{NEUTRAL}'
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
              f'  BR = "ok"\n  STAMP = "off"\n  MUT = "none"\n  MAXCRASH = 1\n  LATEPOST = TRUE\n'
                f'  LOADSTAMP = "any"\n  LFAIL = FALSE\n  FULLW = FALSE\n  COMPACTDROP = FALSE\n{NEUTRAL}'
              f'SPECIFICATION Spec\nINVARIANT TypeOK\nINVARIANT {inv}\n')
    n += 1
# F: apex add31 (stamp + marked load pass) vs 35ee7192 (rep), per write_native_cancel branch
def fcfg(name, lp, stamp, ia, sw, kf, br, mut, inv):
  with open(f"cfg/{name}__{inv}.cfg", "w") as f:
    f.write(f'CONSTANTS\n  OPTION = "opt3"\n  FLIP = TRUE\n  ORDER = "k"\n  LOADPASS = "{lp}"\n'
            f'  CRASH = TRUE\n  ECHO = TRUE\n  LATE = TRUE\n  NOTEXT = TRUE\n  MaxSends = 2\n'
            f'  INACT = {B(ia)}\n  SWITCHW = {B(sw)}\n  KFAIL = {B(kf)}\n'
            f'  BR = "{br}"\n  STAMP = "{stamp}"\n  MUT = "{mut}"\n  MAXCRASH = 2\n  LATEPOST = FALSE\n'
            f'  LOADSTAMP = "any"\n  LFAIL = FALSE\n  FULLW = FALSE\n  COMPACTDROP = FALSE\n{NEUTRAL}'
            f'SPECIFICATION Spec\nINVARIANT TypeOK\nINVARIANT {inv}\n')
fsafety = safety + ["NoRealAbandonedLP", "ReloadNotStuckS", "NoSynthReplayR", "NoAllRealAbandonLP"]
fwits = ["W_NoOmit", "W_NoCont", "W_NoLate", "W_NoUnav", "W_NoPlain", "W_NoMarkedFire", "W_NoSecondCrash"]
lps = {"rep": ("repaired", "off"), "mg": ("marked", "gated"), "ma": ("marked", "always")}
fenvs = {"sel": (0, 0, 0), "inact_w": (1, 1, 0), "inact_nw": (1, 0, 0)}
for lpn, (lp, st) in lps.items():
  rows = [(e, br, ia, sw, kf) for e, (ia, sw, kf) in fenvs.items() for br in ["ok", "U", "N", "B", "D"]]
  rows.append(("kfail", "ok", 0, 0, 1))
  for e, br, ia, sw, kf in rows:
    for inv in fsafety + fwits:
      fcfg(f"AC_F_{lpn}_{e}_{br}", lp, st, ia, sw, kf, br, "none", inv); n += 1
for mut in ["keepstamp", "textstamp"]:
  for br in ["U", "D"]:
    for inv in ["NoRealAbandonedLP", "NoAllRealAbandonLP", "NoRealAbandoned", "ReloadNotStuck", "ReloadNotStuckS", "NoSynthReplay"]:
      fcfg(f"AC_Fmut_{mut}_sel_{br}", "marked", "always", 0, 0, 0, br, mut, inv); n += 1
# F': PR #25 @0afcd5ce impl-faithful (add31 landed): marked, stamp gated sel||switch at cancel,
# switch-only at load, full-history writes on, crash x2
def bcfg(name, ia, sw, kf, br, lf, cd, inv, ls="switch", lq=0, lu=0, rs="queued", lk=0, rg=0, enc="none", shape="same", dd="none", lg=0, dr=0, late=1, cg=0, rd=0):
  with open(f"cfg/{name}__{inv}.cfg", "w") as f:
    f.write(f'CONSTANTS\n  OPTION = "opt3"\n  FLIP = TRUE\n  ORDER = "k"\n  LOADPASS = "marked"\n'
            f'  CRASH = TRUE\n  ECHO = TRUE\n  LATE = {B(late)}\n  NOTEXT = TRUE\n  MaxSends = 2\n'
            f'  INACT = {B(ia)}\n  SWITCHW = {B(sw)}\n  KFAIL = {B(kf)}\n'
            f'  BR = "{br}"\n  STAMP = "gated"\n  MUT = "none"\n  MAXCRASH = 2\n  LATEPOST = FALSE\n'
            f'  LOADSTAMP = "{ls}"\n  LFAIL = {B(lf)}\n  FULLW = TRUE\n  COMPACTDROP = {B(cd)}\n'
            f'  LQUEUE = {B(lq)}\n  LUNAV = {B(lu)}\n  REGSTAMP = "{rs}"\n  LATEKEEP = {B(lk)}\n  REGSPLIT = {B(rg)}\n  REGREFUSE = {B(rg)}\n  ENC = "{enc}"\n  SHAPE = "{shape}"\n  DEDUP = "{dd}"\n  LEGACY = {B(lg)}\n  DUPREAL = {B(dr)}\n  COMPGATE = {B(cg)}\n  REDECL = {B(rd)}\n'
            f'SPECIFICATION Spec\nINVARIANT TypeOK\nINVARIANT {inv}\n')
brows = [(f"{e}_{br}", ia, sw, 0, br, 0) for e, (ia, sw, _) in fenvs.items() for br in ["ok", "U", "N", "B", "D"]]
brows += [("kfail_ok", 0, 0, 1, "ok", 0)]
brows += [(f"{e}_lfail", ia, sw, kf, "ok", 1) for e, (ia, sw, kf) in {"sel": (0, 0, 0), "inact_w": (1, 1, 0), "inact_nw": (1, 0, 0), "kfail": (0, 0, 1)}.items()]
brows += [("swon_lfail", 0, 1, 0, "ok", 1)]
for name, ia, sw, kf, br, lf in brows:
  for inv in fsafety + fwits:
    bcfg(f"AC_pr25b_{name}", ia, sw, kf, br, lf, 0, inv); n += 1
for name, ia, sw, kf, br, lf in [("sel_lfail", 0, 0, 0, "ok", 1), ("sel_U", 0, 0, 0, "U", 0), ("swon_lfail", 0, 1, 0, "ok", 1)]:
  for inv in ["NoSynthReplay", "ReloadNotStuck", "ReloadNotStuckS", "NoRealAbandoned", "NoAllRealAbandonLP"]:
    bcfg(f"AC_pr25bmut_cdrop_{name}", ia, sw, kf, br, lf, 1, inv); n += 1
# candidate fix: stamp what ChatState::new synthesizes regardless of the switch (state.rs:233)
for name, ia, sw, kf, br, lf in [("sel_lfail", 0, 0, 0, "ok", 1), ("sel_B", 0, 0, 0, "B", 0), ("sel_D", 0, 0, 0, "D", 0),
                                 ("kfail_lfail", 0, 0, 1, "ok", 1), ("inact_nw_lfail", 1, 0, 0, "ok", 1)]:
  for inv in fsafety + fwits:
    bcfg(f"AC_pr25bfix_loadstamp_{name}", ia, sw, kf, br, lf, 0, inv, "any"); n += 1
# G: PR #25 @dde7b6cc impl-faithful: queued registration pass (stamp at queue, k then h,
# clear on queue), late-after-prompt keeps the stamp; + LUNAV held rows; + REGSTAMP=all fix
crows = brows + [("sel_lunav", 0, 0, 0, "ok", 0), ("kfail_lunav", 0, 0, 1, "ok", 0)]
for name, ia, sw, kf, br, lf in crows:
  lu = 1 if name.endswith("lunav") else 0
  for inv in fsafety + fwits:
    bcfg(f"AC_pr25c_{name}", ia, sw, kf, br, lf, 0, inv, lq=1, lu=lu, lk=1, rg=1); n += 1
for name, ia, sw, kf, br, lf in [("sel_lfail", 0, 0, 0, "ok", 1), ("kfail_lfail", 0, 0, 1, "ok", 1), ("sel_U", 0, 0, 0, "U", 0), ("sel_N", 0, 0, 0, "N", 0), ("kfail_ok", 0, 0, 1, "ok", 0)]:
  for inv in fsafety + fwits:
    bcfg(f"AC_pr25cdd_{name}", ia, sw, kf, br, lf, 0, inv, lq=1, lk=0, rg=1); n += 1
for name, ia, sw, kf, br, lf in [("sel_B", 0, 0, 0, "B", 0), ("sel_lunav", 0, 0, 0, "ok", 0), ("kfail_lunav", 0, 0, 1, "ok", 0), ("sel_lfail", 0, 0, 0, "ok", 1), ("sel_D", 0, 0, 0, "D", 0)]:
  lu = 1 if name.endswith("lunav") else 0
  for inv in fsafety + fwits:
    bcfg(f"AC_pr25cfix_regall_{name}", ia, sw, kf, br, lf, 0, inv, lq=1, lu=lu, rs="all", lk=1, rg=1); n += 1
for name, ia, sw, kf, br, lf in [("sel_lfail", 0, 0, 0, "ok", 1), ("sel_B", 0, 0, 0, "B", 0)]:
  for inv in ["NoSynthReplay", "ReloadNotStuck", "ReloadNotStuckS", "NoRealAbandoned", "NoAllRealAbandonLP"]:
    bcfg(f"AC_pr25cmut_cdrop_{name}", ia, sw, kf, br, lf, 1, inv, lq=1, lk=1, rg=1); n += 1
# G' fix candidate at 8cbf6bf0: stamp what ChatState::new synthesizes regardless of the switch
for name, ia, sw, kf, br, lf in [("sel_ok", 0, 0, 0, "ok", 0), ("sel_lfail", 0, 0, 0, "ok", 1), ("sel_B", 0, 0, 0, "B", 0), ("sel_D", 0, 0, 0, "D", 0),
                                 ("sel_lunav", 0, 0, 0, "ok", 0), ("kfail_lfail", 0, 0, 1, "ok", 1), ("kfail_lunav", 0, 0, 1, "ok", 0), ("inact_nw_ok", 1, 0, 0, "ok", 0)]:
  lu = 1 if name.endswith("lunav") else 0
  for inv in fsafety + fwits:
    bcfg(f"AC_pr25cfix_loadstamp_{name}", ia, sw, kf, br, lf, 0, inv, "any", lq=1, lu=lu, lk=1, rg=1); n += 1
for base_name, ls in [("AC_pr25c_sel_ok", "switch"), ("AC_pr25cfix_loadstamp_sel_ok", "any"), ("AC_pr25c_sel_lfail", "switch")]:
  lf = 1 if base_name.endswith("lfail") else 0
  for inv in ["W_NoRefuseKeep", "W_NoRefuseResolve"]:
    bcfg(base_name, 0, 0, 0, "ok", lf, 0, inv, ls, lq=1, lk=1, rg=1); n += 1
# H: R3 prompt-between duplicate x encoder, on the 8cbf6bf0 sel_ok env (+ load-stamp fix env)
hinv = fsafety + ["No400FromDup", "NoSilentRealLoss", "NoDupResultShipped", "W_NoDupHist"]
for envn, ls in [("", "switch"), ("fix_", "any")]:
  for shape in ["same", "asst"]:
    for enc in ["messages", "rcg", "native"]:
      for inv in hinv:
        bcfg(f"AC_pr25h_{envn}{shape}_{enc}", 0, 0, 0, "ok", 0, 0, inv, ls, lq=1, lk=1, rg=1, enc=enc, shape=shape); n += 1
# I: apex add33 keep-first knob (design), per knob x row
iinv = fsafety + ["No400FromDup", "NoSilentRealLoss", "NoSilentRealLossKF", "RealResultReachesProvider", "NoDupResultShipped", "LegacyHealed"]
irows = []  # name, ia, sw, kf, br, lf, ls, lu, enc, shape, lg, dr
for envn, ls in [("", "switch"), ("fix_", "any")]:
  for shape in ["same", "asst"]:
    for enc in ["messages", "native", "rcg"]:
      irows.append((f"h_{envn}{shape}_{enc}", 0, 0, 0, "ok", 0, ls, 0, enc, shape, 0, 0))
irows += [("np_fix_sel_D", 0, 0, 0, "D", 0, "any", 0, "none", "same", 0, 0),
          ("np_fix_sel_B", 0, 0, 0, "B", 0, "any", 0, "none", "same", 0, 0),
          ("np_fix_kfail_lfail", 0, 0, 1, "ok", 1, "any", 0, "none", "same", 0, 0),
          ("np_fix_kfail_lunav", 0, 0, 1, "ok", 0, "any", 1, "none", "same", 0, 0)]
irows += [(f"np_inact_w_{br}", 1, 1, 0, br, 0, "switch", 0, "none", "same", 0, 0) for br in ["U", "N", "B", "D"]]
irows += [(f"legacy_fix_{sh}_messages", 0, 0, 0, "ok", 0, "any", 0, "messages", sh, 1, 0) for sh in ["same", "asst"]]
irows += [(f"realdup_fix_{sh}_messages", 0, 0, 0, "ok", 0, "any", 0, "messages", sh, 0, 1) for sh in ["same", "asst"]]
for dd in ["none", "bp", "a", "a_bp"]:
  for name, ia, sw, kf, br, lf, ls, lu, enc, shape, lg, dr in irows:
    for inv in iinv:
      bcfg(f"AC_I_{dd}_{name}", ia, sw, kf, br, lf, 0, inv, ls, lq=1, lu=lu, lk=1, rg=1, enc=enc, shape=shape, dd=dd, lg=lg, dr=dr); n += 1
# I: a true provider duplicate alone (no late synthetic replacement), to isolate RealDup
for dd in ["none", "a_bp"]:
  for sh in ["same", "asst"]:
    for inv in ["No400FromDup", "NoDupResultShipped", "NoSilentRealLossKF", "RealResultReachesProvider", "NoRealDropped", "LegacyHealed"]:
      bcfg(f"AC_Ix_{dd}_realonly_fix_{sh}_messages", 0, 0, 0, "ok", 0, 0, inv, "any", lq=1, lk=1, rg=1, enc="messages", shape=sh, dd=dd, dr=1, late=0); n += 1
# J: pre-run, Q1 switch on + Q2 loadstamp any, PR #25 still @8cbf6bf0 (head unchanged).
# DEDUP none vs a_bp. inact_nw names keep the R1 env; SWITCHW is forced true.
jinv = fsafety
jinv_h = fsafety + ["No400FromDup", "NoSilentRealLoss", "NoSilentRealLossKF",
                    "RealResultReachesProvider", "NoDupResultShipped", "LegacyHealed"]
for dd in ["none", "a_bp"]:
  for name, ia, _sw, kf, br, lf in crows:
    lu = 1 if name.endswith("lunav") else 0
    for inv in jinv:
      bcfg(f"AC_r1r2d_{dd}_{name}", ia, 1, kf, br, lf, 0, inv, "any", lq=1, lu=lu, lk=1, rg=1, dd=dd); n += 1
  for shape in ["same", "asst"]:
    for enc in ["messages", "rcg", "native"]:
      for inv in jinv_h:
        bcfg(f"AC_r1r2d_{dd}_h_{shape}_{enc}", 0, 1, 0, "ok", 0, 0, inv, "any", lq=1, lk=1, rg=1, enc=enc, shape=shape, dd=dd); n += 1
# J: RRP samples on a_bp env rows (informational; not in the 14-inv set)
for name, ia, _sw, kf, br, lf in [("sel_ok",0,1,0,"ok",0),("inact_nw_ok",1,1,0,"ok",0),("sel_D",0,1,0,"D",0),("kfail_ok",0,1,1,"ok",0)]:
  lu = 1 if name.endswith("lunav") else 0
  bcfg(f"AC_r1r2d_a_bp_{name}", ia, 1, kf, br, lf, 0, "RealResultReachesProvider", "any", lq=1, lu=lu, lk=1, rg=1, dd="a_bp"); n += 1
# J @482405ff: same as AC_r1r2d_* plus COMPGATE (add30 B)
for dd in ["none", "a_bp"]:
  for name, ia, _sw, kf, br, lf in crows:
    lu = 1 if name.endswith("lunav") else 0
    for inv in jinv + (["W_NoCompactRefuse"] if dd=="a_bp" else []):
      bcfg(f"AC_pr25j_{dd}_{name}", ia, 1, kf, br, lf, 0, inv, "any", lq=1, lu=lu, lk=1, rg=1, dd=dd, cg=1); n += 1
  for shape in ["same", "asst"]:
    for enc in ["messages", "rcg", "native"]:
      for inv in jinv_h:
        bcfg(f"AC_pr25j_{dd}_h_{shape}_{enc}", 0, 1, 0, "ok", 0, 0, inv, "any", lq=1, lk=1, rg=1, enc=enc, shape=shape, dd=dd, cg=1); n += 1

# K @29a8ab69 (PR #26 head, ff 570d438f; still off c5cb35a7, #25 not merged).
# a+b' (DEDUP=a_bp) + REDECL {off,on}, on the 482405ff env (SWITCHW=true, LOADSTAMP=any, COMPGATE=true).
# bcfg already takes sw, ls, cg, rd, stamp knobs: parameterized for a quick re-run when #25 is
# merged into #26 and c15/c17 stamp legs land.
kinv_env = fsafety + ["No400FromDup", "NoSilentRealLoss", "NoDupResultShipped", "LegacyHealed"]
kinv_h = jinv_h
krows = [("sel_ok",0,0,"ok",0,0), ("sel_lunav",0,0,"ok",0,1), ("inact_nw_ok",1,0,"ok",0,0), ("sel_D",0,0,"D",0,0)]
for rd in [0, 1]:
  tag = "on" if rd else "off"
  for name, ia, kf, br, lf, lu in krows:
    for inv in kinv_env + (["W_NoRedeclGap", "W_NoRedeclDup"] if rd else []):
      bcfg(f"AC_K_{tag}_{name}", ia, 1, kf, br, lf, 0, inv, "any", lq=1, lu=lu, lk=1, rg=1, dd="a_bp", cg=1, rd=rd); n += 1
  for shape in ["same", "asst"]:
    for enc in ["messages", "rcg", "native"]:
      for inv in kinv_h + (["W_NoRedeclGap", "W_NoRedeclDup"] if rd else []):
        bcfg(f"AC_K_{tag}_h_{shape}_{enc}", 0, 1, 0, "ok", 0, 0, inv, "any", lq=1, lk=1, rg=1, enc=enc, shape=shape, dd="a_bp", cg=1, rd=rd); n += 1
print(n)
