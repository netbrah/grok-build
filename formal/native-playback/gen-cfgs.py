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
def np_(tag, mode, cut, hm="split", proj="TRUE", comp="TRUE", mt=4, invs=NPI):
    for inv in invs:
        w(f"NP_{tag}__{inv}", [("MODE", f'"{mode}"'), ("CUT", f'"{cut}"'), ("HISTMODEL", f'"{hm}"'),
          ("INACTIVE_PROJECT", proj), ("COMPACT_DROPS_CLI", comp), ("MaxTurns", mt)], ["TypeOK", inv])
for cut in ["leave", "rewrite", "refuse", "demote"]:
    np_(f"perRow_{cut}", "perRow", cut)
    np_(f"perRow_{cut}_whole", "perRow", cut, hm="whole", invs=["F2Safe", "NoMixedSend", "NoD2UnderSelected", "W_NoCliHist"])
np_("perRow_demote_nocompact", "perRow", "demote", comp="FALSE", invs=["F2Safe", "W_NoReentry", "W_NoDemote"])
np_("perRow_demote_big", "perRow", "demote", mt=6, invs=["F2Safe", "MB_NoWireStaged", "SelectedOnlyMessages"])
np_("constSelected_leave", "constSelected", "leave", invs=["MB_NoWireStaged", "SelectedOnlyMessages", "ProdInactive"])
np_("constInactive_leave", "constInactive", "leave", invs=["MB_NoWireStaged", "SelectedOnlyMessages", "ProdInactive", "F2Safe", "W_NoCliHist"])
# mutant: the Inactive projection of raw server_tool_use removed (b1c061bf pin)
np_("perRow_demote_noproject", "perRow", "demote", proj="FALSE", invs=["NoRawOnInactive"])

print(len([f for f in os.listdir("cfg") if f.endswith(".cfg")]), "cfgs")
