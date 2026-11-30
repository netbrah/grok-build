#!/usr/bin/env python3
"""Writes cfg/*.cfg for every module. Re-run after editing; output is committed."""
import os, itertools
os.chdir(os.path.dirname(os.path.abspath(__file__)))
os.makedirs("cfg", exist_ok=True)
for f in os.listdir("cfg"):
    if f.endswith(".cfg"): os.remove(os.path.join("cfg", f))

def w(name, consts, invs, spec="INIT Init\nNEXT Next"):
    body = "CONSTANTS\n" + "".join(f"  {k} = {v}\n" for k, v in consts) + spec + "\nINVARIANTS " + " ".join(invs) + "\nCHECK_DEADLOCK FALSE\n"
    open(f"cfg/{name}.cfg", "w").write(body)

# ---- StaleHistoryRetry (SHR): C1 / C2 / R2-2 on the kp ladder --------------------------------
S = {  # shape: ADMITTED MaxDiverge MaxLand MaxIter MaxRetry MaxNative SKEW (same as work/hts-stalehistory)
 "admitted_lateack":        ("TRUE", 1, 2, 3, 2, 0, "FALSE"),
 "admitted_lateack_native": ("TRUE", 1, 2, 3, 2, 1, "FALSE"),
 "admitted_native":         ("TRUE", 0, 2, 3, 2, 1, "FALSE"),
 "big":                     ("TRUE", 1, 4, 5, 2, 1, "FALSE"),
 "stress3durable":          ("TRUE", 1, 2, 3, 2, 2, "FALSE"),
 "unadmitted_skew":         ("FALSE", 0, 2, 3, 2, 0, "TRUE"),
 "unadmitted_lateack_skew": ("FALSE", 1, 2, 3, 2, 0, "TRUE"),
}
K = ["ADMITTED", "MaxDiverge", "MaxLand", "MaxIter", "MaxRetry", "MaxNative", "SKEW"]
def shr(v, shape, inv):
    w(f"SHR_{v}_{shape}__{inv}", [("VARIANT", f'"{v}"')] + list(zip(K, S[shape])), ["TypeOK", inv])
V = ["r2", "u1a", "u1b", "u2a", "u2b", "u3a", "u3b"]
for v in V:
    for sh in ["admitted_lateack", "admitted_lateack_native", "big"]: shr(v, sh, "MB_C1")
    for sh in ["admitted_native", "admitted_lateack_native", "big", "stress3durable"]: shr(v, sh, "MB_C2")
    for sh in ["unadmitted_skew", "unadmitted_lateack_skew"]: shr(v, sh, "MB_R22")
    shr(v, "big", "RetrySound")            # directive :151 letter
    for wi in ["W_NoRace", "W_NoDone", "NoDurableRefusal"]: shr(v, "big", wi)   # non-vacuity (expect violated)
for v in ["u3a", "u3b"]: shr(v, "unadmitted_skew", "W_NoDefect")

# ---- SiteAgreement (SA): R2-3 shapes, apex's call ----------------------------------------
SAI = ["MB_R23", "MB_R22", "SelectedImpliesAdmitted", "SentSelectedImpliesAdmitted", "NoRewriteAfterSeal",
       "NoNormalFlowRefusal", "Site2Agree", "W_NoHist", "W_NoSelected"]
for site3, r22, flt in itertools.product(["own", "stored", "poststrip", "apex"], ["race", "defect"], ["FALSE", "TRUE"]):
    tag = f"{site3}_{r22}" + ("_filter" if flt == "TRUE" else "")
    for inv in SAI:
        w(f"SA_{tag}__{inv}", [("SITE3", f'"{site3}"'), ("R22", f'"{r22}"'), ("MIDSWITCH", "TRUE"),
          ("FILTER", flt), ("MaxTurns", 2)], ["TypeOK", inv])

# ---- NativePlayback (NP): switch_projection mode, 11-25, F2 split by kind -----------------
NPI = ["MB_NoWireStaged", "SelectedOnlyMessages", "ProdInactive", "F2Safe", "NoMixedSend", "NoD2UnderSelected",
       "NoInvalidRaw", "NoInventedId", "NoRawOnInactive", "NoCutoverRefusal",
       "W_NoDemote", "W_NoSelectedRaw", "W_NoReentry", "W_NoFlip", "W_NoCliHist"]
def np_(tag, mode, cut, hm="split", proj="TRUE", comp="TRUE", mt=4, invs=NPI, side="off"):
    for inv in invs:
        w(f"NP_{tag}__{inv}", [("MODE", f'"{mode}"'), ("CUT", f'"{cut}"'), ("HISTMODEL", f'"{hm}"'),
          ("INACTIVE_PROJECT", proj), ("COMPACT_DROPS_CLI", comp), ("MaxTurns", mt), ("SIDEARM", f'"{side}"')],
          ["TypeOK", inv])
for cut in ["leave", "rewrite", "refuse", "demote"]:
    np_(f"perRow_{cut}", "perRow", cut)
    np_(f"perRow_{cut}_whole", "perRow", cut, hm="whole", invs=["F2Safe", "NoMixedSend", "NoD2UnderSelected", "W_NoCliHist"])
np_("perRow_demote_nocompact", "perRow", "demote", comp="FALSE", invs=["F2Safe", "W_NoReentry", "W_NoDemote"])
np_("perRow_demote_big", "perRow", "demote", mt=6, invs=["F2Safe", "MB_NoWireStaged", "SelectedOnlyMessages"])
np_("constSelected_leave", "constSelected", "leave", invs=["MB_NoWireStaged", "SelectedOnlyMessages", "ProdInactive"])
np_("constInactive_leave", "constInactive", "leave", invs=["MB_NoWireStaged", "SelectedOnlyMessages", "ProdInactive", "F2Safe", "W_NoCliHist"])
# mutant: the Inactive projection of raw server_tool_use removed (b1c061bf pin)
np_("perRow_demote_noproject", "perRow", "demote", proj="FALSE", invs=["NoRawOnInactive"])

# side-call arm (EL gate 7b, PR #28; apex ruling 6): r2 = neutral entry, r2live/f8live = live lastMode
SIDE = ["NoToolSearchOnSideCallWire", "NoSideCallRefusal", "MB_NoWireStaged", "F2Safe",
        "W_NoSideCall", "W_NoSideWithDisc", "W_NoSelectedSideEntry"]
for arm in ["r2", "r2live", "f8live", "rawMut"]:
    np_(f"perRow_demote_side_{arm}", "perRow", "demote", side=arm, invs=SIDE)

# ---- R23Turn (RT): R2-3 per prompt, FILTER as a mid-turn config event (apex ruling 3) ------
RTI = ["MB_R23", "MB_R22", "NoNormalFlowRefusal", "BoundedRefusal", "Site3Agree", "F2Safe"]
RTW = ["W_NoRefusal", "W_NoEvent", "W_NoRecovery", "W_NoSelectedSend", "W_NoDemote", "W_NoMultiIter"]
def rt(tag, site3, r22, fm, dem, invs, d="cfg", mp=3):
    for inv in invs:
        body = [("SITE3", f'"{site3}"'), ("R22", f'"{r22}"'), ("FILTERMODE", f'"{fm}"'), ("DEMOTE", dem),
                ("MaxPrompts", mp), ("MaxIters", 2), ("MaxEvents", 1)]
        txt = "CONSTANTS\n" + "".join(f"  {k} = {v}\n" for k, v in body) + "INIT Init\nNEXT Next\nINVARIANTS " + inv + "\nCHECK_DEADLOCK FALSE\n"
        open(f"{d}/RT_{tag}__{inv}.cfg", "w").write(txt)
for site3, r22, fm in itertools.product(["own", "poststrip", "apex", "storedPost"], ["race", "defect"], ["none", "midturn", "static"]):
    rt(f"{site3}_{r22}_{fm}", site3, r22, fm, "TRUE", RTI)
for r22, fm in itertools.product(["race", "defect"], ["none", "midturn"]):
    rt(f"storedPost_{r22}_{fm}_nodemote", "storedPost", r22, fm, "FALSE", RTI)
rt("storedPost_defect_midturn", "storedPost", "defect", "midturn", "TRUE", RTW)
rt("apex_defect_midturn", "apex", "defect", "midturn", "TRUE", ["W_NoRefusal", "W_NoEvent"])
# kp-u3 pending (brief t4 / t5 -> SEQUENCE 5f): not run until kp-u3 sha; selected by cp into cfg/
os.makedirs("cfg-pending", exist_ok=True)
rt("kpu3_t4", "storedPost", "defect", "midturn", "TRUE", ["BoundedRefusal", "W_NoRefusal", "MB_R23"], d="cfg-pending")
rt("kpu3_t5", "storedPost", "defect", "none", "TRUE", ["Site3Agree", "F2Safe", "MB_R22", "W_NoDemote"], d="cfg-pending")
rt("kpu3_t5_mut_apex", "apex", "defect", "none", "TRUE", ["Site3Agree"], d="cfg-pending")

# ---- FormLatch (FL): ruling 8 latch d2_sent_since_cut + r9/r10/r13, kp-u4 brief ----------
FLI = ["NoRawReplayWhileLatched", "LatchClearsOnlyAtCompaction", "ResumeRestoresLatch",
       "NoFlipExceptAfterCompaction", "NoMixedSend", "F2Safe", "MB_NoWireStaged", "NoSigBreak",
       "ThinkingContiguous", "NoDropInOpenTurn", "NoRawSentSplit", "F2Test", "F6Test",
       "NoFlipStrict", "ThinkingContiguousLiteral"]
# NoOrphanReplay RETIRED by apex ruling 14 (HANDOFF-apex-harness.md:279-324@d9d937d): orphans may
# replay. one retired row stays (FL_latch_orphan__NoOrphanReplay, expected violated); the replacement
# NoForeignCiphertextAfterProjectedSwitch lives in CipherSwitch (FC_*).
FLW = ["W_f1", "W_f2", "W_f3", "W_f5", "W_f6", "W_RawReturn", "W_Continue"]
def fl(tag, fix="latch", mut="none", src="flag", fork="TRUE", dsc="FALSE", orph="FALSE", mt=3, invs=FLI):
    for inv in invs:
        w(f"FL_{tag}__{inv}", [("FIX", f'"{fix}"'), ("MUT", f'"{mut}"'), ("LATCHSRC", f'"{src}"'), ("FORK", fork),
          ("DSC", dsc), ("ORPHAN", orph), ("MaxItems", 2), ("MaxTurns", mt)], [inv])
fl("latch"); fl("latch", invs=FLW)
fl("latch_dsc", dsc="TRUE"); fl("latch_dsc", dsc="TRUE", invs=["W_f6"])
fl("latch_orphan", orph="TRUE"); fl("latch_orphan", orph="TRUE", invs=["W_Orphan", "NoOrphanReplay"])
fl("latch_nofork", fork="FALSE")
fl("latch_boundary", src="boundary")
fl("demote", fix="demote"); fl("item", fix="item")
for m in ["noClear", "noSet", "noCut", "clearOnSwitch", "resumeLoses", "freshChild", "unsticky"]:
    fl(f"mut_{m}", mut=m)
fl("mut_clearIgnoresPrefix_dsc", mut="clearIgnoresPrefix", dsc="TRUE")
fl("mut_freshChild_dsc", mut="freshChild", dsc="TRUE")
fl("latch_big", mt=4, invs=FLI[:13])
# availability: W_f1 violated = a blocked session reaches Selected again; W_RawReturn violated = a
# retained D2-sent item is later sent raw
fl("mut_noClear", mut="noClear", invs=["W_f1"]); fl("latch_dsc", dsc="TRUE", invs=["W_f1", "W_RawReturn"])
fl("latch_boundary", src="boundary", invs=["W_RawReturn"]); fl("item", fix="item", invs=["W_RawReturn"])
fl("latch_big", mt=4, invs=["W_RawReturn", "W_f1"])

# ---- CipherSwitch (FC): apex ruling 14, NoForeignCiphertextAfterProjectedSwitch, holes h1/h2, item 3 ----
FCI = ["NoForeignCiphertextAfterProjectedSwitch", "NFC_AnySwitch", "NFC_Scoped", "NFC_ScopedAny",
       "NoForeignMinterAfterProjectedSwitch", "NoForeignMinterCt", "NoNonClaudeSig", "NoOrphanReplay_RETIRED"]
def fc(tag, h1="FALSE", h2="off", r8="off", doom="TRUE", pre="TRUE", az=False, mut="none", invs=FCI):
    models, claude, azs = ('{"c1", "g1", "g2"}', '{"c1"}', '{"g1", "g2"}') if az else ('{"c1", "c2", "g1"}', '{"c1", "c2"}', '{"g1"}')
    for inv in invs:
        w(f"FC_{tag}__{inv}", [("MODELS", models), ("CLAUDE", claude), ("AZ", azs), ("H1", h1), ("H2", f'"{h2}"'),
          ("R8", f'"{r8}"'), ("DOOM", doom), ("PRE", pre), ("AZKEEP", "TRUE" if az else "FALSE"),
          ("MUT", f'"{mut}"'), ("MaxItems", 3), ("MaxSends", 4), ("MaxSwitch", 3)], ["TypeOK", inv])
for r8 in ["off", "on", "item3"]:
    pfx = "" if r8 == "off" else f"{r8}_"
    for orph in [True, False]:
        o = dict() if orph else dict(doom="FALSE", pre="FALSE")
        sfx = "" if orph else "_noorph"
        fc(f"{pfx}base{sfx}", r8=r8, **o)
        fc(f"{pfx}h1{sfx}", h1="TRUE", r8=r8, **o)
        fc(f"{pfx}h2skip{sfx}", h2="skip", r8=r8, **o)
        fc(f"{pfx}h2code{sfx}", h2="code", r8=r8, **o)
        fc(f"{pfx}h1_h2code{sfx}", h1="TRUE", h2="code", r8=r8, **o)
fc("base", invs=["W_ProjWork", "W_OrphanCt", "W_OrphanCtAfterProj", "W_SendAfterProj"])
fc("h1", h1="TRUE", invs=["W_Mid"]); fc("h2skip", h2="skip", invs=["W_Mid"])
fc("h2code", h2="code", invs=["W_ProjWork"])
fc("azkeep", az=True); fc("azkeep", az=True, invs=["W_ProjWork"])
fc("mut_noProject", mut="noProject"); fc("mut_noneKept", mut="noneKept")

print(len([f for f in os.listdir("cfg") if f.endswith(".cfg")]), "cfgs")
