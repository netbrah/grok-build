#!/usr/bin/env python3
"""Writes cfg/*.cfg for every module. Re-run after editing; output is committed."""
import os, itertools
os.chdir(os.path.dirname(os.path.abspath(__file__)))
os.makedirs("cfg", exist_ok=True)
for f in os.listdir("cfg"):
    if f.endswith(".cfg"): os.remove(os.path.join("cfg", f))

def w(name, consts, invs, spec="INIT Init\nNEXT Next", hdr=None):
    body = (f"\\* {hdr}\n" if hdr else "") + "CONSTANTS\n" + "".join(f"  {k} = {v}\n" for k, v in consts) + spec + "\nINVARIANTS " + " ".join(invs) + "\nCHECK_DEADLOCK FALSE\n"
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
# NP_XTRA (kpih pr75 v3, ruling 8.1): checked on every NP shape
NP_XTRA = ["LatchHoldsUntilCut", "W_NoForcedInactive", "W_NoReleaseAfterCut", "NoSilentLatchLoss", "W_NoLatchedEmptyHist"]
# COMPACT_RELEASE (pr75 v4) follows comp: on in every shape that compacts, off in the no-compaction shapes
def np_(tag, mode, cut, hm="split", proj="TRUE", comp="TRUE", mt=4, invs=NPI, side="off", resume="carry", pullsrc="session", derive="TRUE", store="explicit", dpersist="TRUE", legacy="FALSE", over="FALSE", hdr=None):
    for inv in list(invs) + [x for x in NP_XTRA if x not in invs]:
        w(f"NP_{tag}__{inv}", [("MODE", f'"{mode}"'), ("CUT", f'"{cut}"'), ("HISTMODEL", f'"{hm}"'),
          ("INACTIVE_PROJECT", proj), ("COMPACT_DROPS_CLI", comp), ("MaxTurns", mt), ("SIDEARM", f'"{side}"'),
          ("RESUME", f'"{resume}"'),
          ("COMPACT_RELEASE", comp),
          ("PULLSRC", f'"{pullsrc}"'), ("DERIVE", derive),
          ("STORE", f'"{store}"'), ("DERIVE_PERSIST", dpersist), ("LEGACY_OWES", legacy), ("OVERLATCH", over)],
          ["TypeOK", inv], hdr=hdr)
for cut in ["leave", "rewrite", "refuse", "demote"]:
    np_(f"perRow_{cut}", "perRow", cut)
    np_(f"perRow_{cut}_whole", "perRow", cut, hm="whole", invs=["F2Safe", "NoMixedSend", "NoD2UnderSelected", "W_NoCliHist"])
np_("perRow_demote_nocompact", "perRow", "demote", comp="FALSE", invs=["F2Safe", "W_NoReentry", "W_NoDemote"])
# negative control (kpih pr75, ruling 8.1), kept after lab #158 C2 as a mutant pin: model of pre-C2 code (RESUME=pull regression).
# the no-latch resume gap (remote/pull.rs:175 -> spawn.rs:1547-1551)
# re-enters Selected without a compaction once the switch drop has emptied Discovery. Must violate.
np_("neg_resumeNoLatch", "perRow", "demote", comp="FALSE", invs=["W_NoReentry"], resume="pull", hdr="model of pre-C2 code (RESUME=pull regression); mutant pin kept after lab #158 C2")
np_("neg_resumeNoLatch_leave", "perRow", "leave", comp="FALSE", invs=["W_NoReentry"], resume="pull", hdr="model of pre-C2 code (RESUME=pull regression); mutant pin kept after lab #158 C2")
# v5: a fork child's backend registration carries no latch (fork.rs:175-191@55cc75b0a), so pulling a fork loses it even with
# RESUME = carry. Must violate LatchHoldsUntilCut (a gap per HL ruling, fixed in EL's C3b).
# v5.1: HL ruled the backend fork registration must carry the source latch (EL's C3b). The two pre-C3b shapes stay as
# mutant pins (cfg header "model of pre-C3b code", expected V); the post-C3b shapes PULLSRC = "forkCarry" expect P.
np_("neg_forkPullNoLatch", "perRow", "leave", invs=["W_NoReentry"], pullsrc="fork", hdr="model of pre-C3b code: fork-child pull, backend registration carries no latch (fork.rs:175-191@55cc75b0a); PULLSRC=fork; mutant pin kept after EL C3b")
np_("neg_forkPullNoLatch_demote", "perRow", "demote", invs=["W_NoReentry"], pullsrc="fork", hdr="model of pre-C3b code: fork-child pull, backend registration carries no latch (fork.rs:175-191@55cc75b0a); PULLSRC=fork; mutant pin kept after EL C3b")
np_("forkCarry_leave", "perRow", "leave", invs=["W_NoReentry"], pullsrc="forkCarry", hdr="post-C3b: fork-child pull, fork_export_metadata carries the source latch (fork.rs:170-196, EL C3b); PULLSRC=forkCarry")
np_("forkCarry_demote", "perRow", "demote", invs=["W_NoReentry"], pullsrc="forkCarry", hdr="post-C3b: fork-child pull, fork_export_metadata carries the source latch (fork.rs:170-196, EL C3b); PULLSRC=forkCarry")
# v6/v7 (HL): at 22b443bb a LocalResume derive (stored latch None, latch derived from Discovery) was not persisted or pushed: the only
# writers were turn.rs:3711-3713 and compaction.rs:3481-3483, and the derived latch only filled the actor mutex. C3c (dfb7236b) writes it
# through in load_light (persistence.rs:3547-3562), so STORE=explicit DERIVE_PERSIST=TRUE is now the default shape of every np_ cfg. derive -> Pull (fresh dir, latch None) -> Turn reaches Selected with no compaction.
# STORE = explicit tracks what summary.json / the remote hold. neg = pre-C3c pin (V), writeThrough = post-C3c arm (P).
np_("live_perRow_leave", "perRow", "leave", invs=["W_NoReentry"], store="live")
np_("live_perRow_demote", "perRow", "demote", invs=["W_NoReentry"], store="live")
np_("neg_deriveNoPersist", "perRow", "leave", invs=["W_NoReentry"], store="explicit", dpersist="FALSE",
    hdr="model of pre-C3c code: LocalResume derive is not persisted or pushed (persistence.rs:1289-1303 resolve_initial is pure, spawn.rs:1547-1583 only fills the actor mutex @22b443bb); STORE=explicit DERIVE_PERSIST=FALSE; mutant pin kept after C3c")
np_("neg_deriveNoPersist_demote", "perRow", "demote", invs=["W_NoReentry"], store="explicit", dpersist="FALSE",
    hdr="model of pre-C3c code: LocalResume derive is not persisted or pushed (persistence.rs:1289-1303 resolve_initial is pure, spawn.rs:1547-1583 only fills the actor mutex @22b443bb); STORE=explicit DERIVE_PERSIST=FALSE; mutant pin kept after C3c")
np_("deriveWriteThrough_leave", "perRow", "leave", invs=["W_NoReentry"], store="explicit", dpersist="TRUE",
    hdr="post-C3c: LocalResume derive writes the derived latch through (summary.json and remote); STORE=explicit DERIVE_PERSIST=TRUE")
np_("deriveWriteThrough_demote", "perRow", "demote", invs=["W_NoReentry"], store="explicit", dpersist="TRUE",
    hdr="post-C3c: LocalResume derive writes the derived latch through (summary.json and remote); STORE=explicit DERIVE_PERSIST=TRUE")
# v7 (HL): known residual in post-C3c code, pinned as V, not a fix. A fork of a never-reopened legacy session copies a None latch
# (copy.rs:596-601) and registers it as None (fork.rs:175-194); the child has no derive until its first load_light (persistence.rs:3547-3561),
# so a pull before that drops the latch the derive would have given. Same state as any unopened legacy session (stored none, hist with
# Discovery, latch not yet derived), plus LEGACY_OWES so the loss counts.
np_("neg_forkLegacyUnopened", "perRow", "leave", invs=["W_NoReentry"], pullsrc="forkCarry", legacy="TRUE",
    hdr="known residual in post-C3c code: fork of a never-reopened legacy session copies a None latch (copy.rs:596-601) and registers it None (fork.rs:175-194); a pull before the child's first load_light (persistence.rs:3547-3561) drops the owed latch; LEGACY_OWES=TRUE; V pin, not a fix")
np_("neg_forkLegacyUnopened_demote", "perRow", "demote", invs=["W_NoReentry"], pullsrc="forkCarry", legacy="TRUE",
    hdr="known residual in post-C3c code: fork of a never-reopened legacy session copies a None latch (copy.rs:596-601) and registers it None (fork.rs:175-194); a pull before the child's first load_light (persistence.rs:3547-3561) drops the owed latch; LEGACY_OWES=TRUE; V pin, not a fix")
# v8 (PROVISIONAL @726a9b94, pending EL's dormant-share change): ruling R-8.1a. A dormant writer carries the remote latch
# verbatim (remote/latch_carry.rs:27-54), so a stale Some(true) can outlive the live clear; over-latching may cost only
# W_NoForcedInactive. Every NP property on each perRow cut with OVERLATCH on; diff against the perRow_* rows.
for cut in ["leave", "rewrite", "refuse", "demote"]:
    np_(f"over_perRow_{cut}", "perRow", cut, over="TRUE",
        hdr="PROVISIONAL v8 @726a9b94: R-8.1a over-latching (dormant writer carries a stale-true remote latch verbatim); OVERLATCH=TRUE")
np_("over_perRow_demote_nocompact", "perRow", "demote", comp="FALSE", invs=["F2Safe", "W_NoReentry", "W_NoDemote"], over="TRUE",
    hdr="PROVISIONAL v8 @726a9b94: R-8.1a over-latching, no compaction; OVERLATCH=TRUE")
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
# ruling 15 (HANDOFF-apex-harness.md:330-380@833b1e4): NFC_R15 (ScopedAny + carve-outs A, B), o1-o3, policies
FCI = ["NoForeignCiphertextAfterProjectedSwitch", "NFC_AnySwitch", "NFC_Scoped", "NFC_ScopedAny", "NFC_R15",
       "NoForeignMinterAfterProjectedSwitch", "NoForeignMinterCt", "NoNonClaudeSig", "NoOrphanReplay_RETIRED",
       "O1_OrphanStripped", "O2_T0Kept", "O3_GateNotBypassed"]
def fc(tag, h1="FALSE", h2="off", r8="off", doom="TRUE", pre="TRUE", az=False, mut="none", invs=FCI,
       fix="skip", pol="switch", pend="mem", crash="FALSE", side="FALSE", legacy="FALSE", gate="FALSE",
       pins="untagged", p400="FALSE", p5="FALSE", msw=3, neut="FALSE", ic="none", ms=4, cc=False, fam3="FALSE", pfail="FALSE", clearall="TRUE", sidehook="FALSE"):
    models, claude, azs = ('{"c1", "g1", "g2"}', '{"c1"}', '{"g1", "g2"}') if az else ('{"c1", "c2", "g1"}', '{"c1", "c2"}', '{"g1"}')
    if cc: models, claude, azs = '{"c1", "c2"}', '{"c1", "c2"}', '{}'  # Claude-only: isolates carve-out B
    for inv in invs:
        w(f"FC_{tag}__{inv}", [("MODELS", models), ("CLAUDE", claude), ("AZ", azs), ("H1", h1), ("H2", f'"{h2}"'),
          ("R8", f'"{r8}"'), ("DOOM", doom), ("PRE", pre), ("AZKEEP", "TRUE" if az else "FALSE"),
          ("MUT", f'"{mut}"'), ("OWNERFIX", f'"{fix}"'), ("POLICY", f'"{pol}"'), ("PEND", f'"{pend}"'),
          ("CRASH", crash), ("SIDE", side), ("LEGACY", legacy), ("GATE", gate), ("PINCASE", f'"{pins}"'),
          ("PROV400", p400), ("P5INIT", p5), ("NEUT", neut), ("INITCASE", f'"{ic}"'), ("FAM3", fam3), ("PFAIL", pfail), ("CLEARALL", clearall), ("SIDEHOOK", sidehook), ("MaxItems", 3), ("MaxSends", ms), ("MaxSwitch", msw)], ["TypeOK", inv])
for fx in ["skip", "nearest"]:
    fp = "" if fx == "skip" else "fix_"
    for r8 in ["off", "on", "item3"]:
        pfx = fp + ("" if r8 == "off" else f"{r8}_")
        for orph in [True, False]:
            o = dict(fix=fx) if orph else dict(doom="FALSE", pre="FALSE", fix=fx)
            sfx = "" if orph else "_noorph"
            fc(f"{pfx}base{sfx}", r8=r8, **o)
            fc(f"{pfx}h1{sfx}", h1="TRUE", r8=r8, **o)
            fc(f"{pfx}h2skip{sfx}", h2="skip", r8=r8, **o)
            fc(f"{pfx}h2code{sfx}", h2="code", r8=r8, **o)
            fc(f"{pfx}h1_h2code{sfx}", h1="TRUE", h2="code", r8=r8, **o)
    fc(f"{fp}azkeep", az=True, fix=fx); fc(f"{fp}azkeep_h1", az=True, h1="TRUE", fix=fx)
    fc(f"{fp}base", fix=fx, invs=["W_ProjWork", "W_OrphanCt", "W_OrphanCtAfterProj", "W_SendAfterProj", "W_T0"])
    fc(f"{fp}h1", h1="TRUE", fix=fx, invs=["W_Mid", "W_CarveB"])
fc("h2skip", h2="skip", invs=["W_Mid"]); fc("h2code", h2="code", invs=["W_ProjWork"])
fc("azkeep", az=True, invs=["W_ProjWork"])
fc("mut_noProject", mut="noProject"); fc("mut_noneKept", mut="noneKept")
# r15 item 3 (pending øp): close h1 at the next send vs at turn end; item 3, orphans on
POLI = ["NoNonClaudeSig", "NoForeignMinterCt", "NFC_R15", "NoForeignMinterAfterProjectedSwitch", "O1_OrphanStripped"]
SHAPES = {"h1": dict(h1="TRUE"), "h2skip": dict(h2="skip"), "h1_h2code_crash": dict(h1="TRUE", h2="code", crash="TRUE"),
          "h1_side": dict(h1="TRUE", side="TRUE")}
for pol in ["switch", "nextSend", "turnEnd"]:
    for pend in (["mem"] if pol == "switch" else ["mem", "persist"]):
        for shp, kw in SHAPES.items():
            fc(f"pol_{pol}_{pend}_{shp}", r8="item3", pol=pol, pend=pend, invs=POLI, **kw)
            if pol != "switch": fc(f"pol_{pol}_{pend}_{shp}", r8="item3", pol=pol, pend=pend, invs=["W_Hook"], **kw)
fc("pol_nextSend_mem_h1_side", r8="item3", pol="nextSend", h1="TRUE", side="TRUE", invs=["W_Side"])

# r15 addenda C: legacy-only orphan generator (apex @e74e128/d8a8462) vs the r14 generator (item3_* rows)
LEGI = ["NoForeignCiphertextAfterProjectedSwitch", "NFC_R15", "NoNonClaudeSig", "NoForeignMinterAfterProjectedSwitch",
        "O1_OrphanStripped", "P5_NoOrphanSig"]
for shp, kw in {"base": {}, "h1": dict(h1="TRUE"), "h2skip": dict(h2="skip"), "h1_h2code": dict(h1="TRUE", h2="code")}.items():
    for fx in ["skip", "nearest"]:
        fc(("leg_" if fx == "skip" else "fix_leg_") + f"item3_{shp}", r8="item3", doom="FALSE", legacy="TRUE", fix=fx, invs=LEGI, **kw)
# r15 addenda A: send-time mint-tag gate cases on h1 (finding 7 corrected), with the 400 view
for pc in ["untagged", "same", "mismatch", "oneT", "oneI"]:
    fc(f"gate_{pc}_h1", h1="TRUE", r8="item3", doom="FALSE", legacy="TRUE", gate="TRUE", pins=pc, p400="TRUE", msw=1,
       invs=["NoClaudeCtOnResponses", "No400", "Err1", "Err2"])
# r15 addenda B/D/E + addendum 3 (@ddbdb40): policy x case, 400/retry counts (gate on, untagged =
# RetainOptimistic worst case), neutral render on. t4'' primary, fwd comparison, t4' flagged (withdrawn)
PCI = ["P5_NoOrphanSig", "NoNonClaudeSig", "NoClaudeCtOnResponses", "R13_OpenTurnClaudeKept",
       "No400", "Err1", "Err2", "NoWipe"]
POLS = {"t4pp": dict(r8="t4pp"), "fwd": dict(r8="item3"), "current": dict(r8="on"),
        "next": dict(r8="item3", pol="nextSend", pend="persist"), "end": dict(r8="item3", pol="turnEnd", pend="persist"),
        "t4ppnext": dict(r8="t4pp", pol="nextSend", pend="persist"), "FLAGGED_t4p": dict(r8="t4p"), "t4ppb": dict(r8="t4ppb")}
CASES = {"p5": dict(h1="TRUE", p5="TRUE"), "h1": dict(h1="TRUE"), "h2skip": dict(h2="skip"),
         "crash": dict(h1="TRUE", h2="code", crash="TRUE"), "side": dict(h1="TRUE", side="TRUE")}
for pn, pk in POLS.items():
    for cn, ck in CASES.items():
        fc(f"pc_{pn}_{cn}", doom="FALSE", legacy="TRUE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1,
           invs=PCI, **pk, **ck)
fc("pc_fwd_p5", h1="TRUE", p5="TRUE", r8="item3", doom="FALSE", legacy="TRUE", gate="TRUE", p400="TRUE",
   neut="TRUE", msw=1, invs=["W_P5Reach", "W_Neut"])
# np-fix-orphan-owner kept as a variant only (dropped job): one row per hazard on h1
fc("pc_fwd_fixvariant_h1", h1="TRUE", r8="item3", doom="FALSE", legacy="TRUE", gate="TRUE", p400="TRUE",
   neut="TRUE", msw=1, fix="nearest", invs=PCI)
# t4'' unit cases n1 / n2 / n3 (fixed start on c1, no switch, two sends), under each encoder rule
NI = ["N1_NoForeignBehindNeutral", "N2_ClaudeBehindNeutralKept", "N3_NoOwnerlessSig", "R13_OpenTurnClaudeKept"]
for n in ["n1", "n2", "n3"]:
    for rn, r8 in [("t4pp", "t4pp"), ("t4ppb", "t4ppb"), ("fwd", "item3"), ("current", "on"), ("FLAGGED_t4p", "t4p")]:
        fc(f"n_{n}_{rn}", r8=r8, doom="FALSE", pre="FALSE", neut="TRUE", ic=n, msw=0, ms=2, invs=NI)
# o2 pin under the shared skip-None helper, with the neutral render
fc("o2_neut_h1", h1="TRUE", r8="t4pp", doom="FALSE", legacy="TRUE", neut="TRUE", invs=["O2_T0Kept", "W_T0"])

# FOR-8 P2: carve-out B, NFC_ScopedAny / NFC_R15 (encoder owner) / NFC_R15H (t4'' helper owner) on h1, h2skip.
# generators: r14 (doom orphans, FLAGGED, withdrawn premise) vs leg (add.2 narrowed: legacy no-model_id only)
P2I = ["NFC_ScopedAny", "NFC_R15", "NFC_R15H", "NoForeignMinterAfterProjectedSwitch", "NoNonClaudeSig", "W_CarveB"]
P2G = {"FLAGGEDr14": dict(), "leg": dict(doom="FALSE", legacy="TRUE")}
for gn, gk in P2G.items():
    for r8 in ["off", "t4pp"]:
        fc(f"p2_{gn}_{r8}_h1", h1="TRUE", r8=r8, invs=P2I, **gk)
        fc(f"p2_{gn}_{r8}_h2skip", h2="skip", r8=r8, invs=P2I, **gk)
        fc(f"p2_{gn}_{r8}_cc_h1", h1="TRUE", r8=r8, cc=True, invs=P2I, **gk)
# t4ppb ~ apex add.5 optional narrowing (owner only from the item's own response; legacy None unresolved), needs øp
for shp, kw in {"h1": dict(h1="TRUE"), "h2skip": dict(h2="skip"), "base": {}}.items():
    fc(f"p2_leg_t4ppb_{shp}", r8="t4ppb", doom="FALSE", legacy="TRUE", invs=P2I, **kw)

# FOR-8 P3: project-at-next-send vs project-at-turn-end under t4'' + PROV400 (gate on, untagged = RetainOptimistic).
# noleg cases (no stored orphan) attribute every 400 to the switch path; p5 uses its fixed legacy start.
P3I = ["NoNonClaudeSig", "NoClaudeCtOnResponses", "P5_NoOrphanSig", "R13_OpenTurnClaudeKept", "No400", "Err1", "Err2", "NoWipe"]
P3P = {"switch": dict(), "nextP": dict(pol="nextSend", pend="persist"), "endP": dict(pol="turnEnd", pend="persist"),
       "nextM": dict(pol="nextSend", pend="mem"), "endM": dict(pol="turnEnd", pend="mem")}
P3C = {"h1": dict(h1="TRUE"), "resume": dict(h1="TRUE", h2="code"), "side": dict(h1="TRUE", side="TRUE"),
       "crash": dict(h1="TRUE", h2="code", crash="TRUE")}
for pn, pk in P3P.items():
    for cn, ck in P3C.items():
        fc(f"p3_{pn}_{cn}", r8="t4pp", doom="FALSE", pre="FALSE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1, invs=P3I, **pk, **ck)
    fc(f"p3_{pn}_p5", r8="t4pp", doom="FALSE", legacy="TRUE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1, h1="TRUE", p5="TRUE", invs=P3I, **pk)
fc("p3_nextP_resume", r8="t4pp", doom="FALSE", pre="FALSE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1, h1="TRUE", h2="code",
   pol="nextSend", pend="persist", invs=["W_Hook"])
fc("p3_endP_resume", r8="t4pp", doom="FALSE", pre="FALSE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1, h1="TRUE", h2="code",
   pol="turnEnd", pend="persist", invs=["W_Hook"])

# FOR-8 P4: mint-tag gate (conversation.rs:157-169,171-226@48d5b010) runs after h1; compares pins, not providers.
# noleg: only the h1 path carries Claude ciphertext to the Responses target; leg_base: a legacy (untagged) record, no switch.
P4I = ["NoClaudeCtOnResponses", "No400", "Err1", "W_GateSeen"]
for pc in ["untagged", "same", "mismatch", "oneT", "oneI"]:
    fc(f"gate4_{pc}_h1", h1="TRUE", r8="t4pp", doom="FALSE", pre="FALSE", gate="TRUE", pins=pc, p400="TRUE", msw=1, invs=P4I)
    fc(f"gate4_{pc}_leg_base", r8="t4pp", doom="FALSE", legacy="TRUE", gate="TRUE", pins=pc, p400="TRUE", msw=0,
       invs=["NoClaudeCtOnResponses", "No400"])

# FOR-8 r2 Q1: OwnerHelper unit cases (add.5 :618-711@b032844): n1-n6, t5b, o2 per owner rule x slug rule
OHI = ["N1", "N2", "N3", "N4a", "N4b", "N5", "N6", "T5b", "O2", "T5bCross"]
for rule in ["fwd", "narrow", "prevbuf", "stalebuf", "today"]:
    for slug in ["t5b", "bug0937", "f8"]:
        for inv in OHI:
            w(f"OH_{rule}_{slug}__{inv}", [("RULE", f'"{rule}"'), ("SLUG", f'"{slug}"')], [inv])

# FOR-8 r2 Q1: real add.5 narrowing (shared helper: encoder t4ppb half + projection "narrow") vs the t4ppb proxy
for gn, gk in P2G.items():
    for shp, kw in {"h1": dict(h1="TRUE"), "h2skip": dict(h2="skip"), "base": {}}.items():
        fc(f"q1_{gn}_narrow_{shp}", r8="t4ppb", fix="narrow", invs=P2I, **gk, **kw)
        fc(f"q1_{gn}_proxy_{shp}", r8="t4ppb", invs=P2I, **gk, **kw)

# FOR-8 r2 Q2/Q3: family 3 (lenient Responses row) and the implemented marker (@3fa7e079) on the P3 cases
Q3I = ["NoNonClaudeSig", "NoClaudeCtOnResponses", "P5_NoOrphanSig", "R13_OpenTurnClaudeKept",
       "No400", "Err1", "Err2", "Err3", "NoWipe", "NoDrop3", "Drop1"]
Q3P = {"switch": dict(), "nextP": dict(pol="nextSend", pend="persist"), "nextM": dict(pol="nextSend", pend="mem"),
       "impl": dict(pol="nextSend", pend="impl")}
for f3, f3n in [("FALSE", "strict"), ("TRUE", "fam3")]:
    for pn, pk in Q3P.items():
        if f3 == "FALSE" and pn == "switch": continue   # = P3 switch rows (regression)
        for cn, ck in P3C.items():
            fc(f"q3_{f3n}_{pn}_{cn}", r8="t4pp", doom="FALSE", pre="FALSE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1,
               fam3=f3, invs=Q3I, **pk, **ck)
        fc(f"q3_{f3n}_{pn}_p5", r8="t4pp", doom="FALSE", legacy="TRUE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1,
           h1="TRUE", p5="TRUE", fam3=f3, invs=Q3I, **pk)
# marker vs persisted-derived on a mid-turn round trip (two switches)
for pn in ["nextP", "impl"]:
    fc(f"q3_strict_{pn}_h1rt", r8="t4pp", doom="FALSE", pre="FALSE", gate="TRUE", p400="TRUE", neut="TRUE", msw=2, h1="TRUE",
       invs=["NoNonClaudeSig", "NoClaudeCtOnResponses", "No400"], **Q3P[pn])

# FOR-8 r2 steering (10:16): gap A variants on the implemented marker. implI = clears on every outcome
# (as at 3fa7e079), implII = clears on Applied/NoMatch only. optional SIDEHOOK on the side window (labelled OPT).
QAP = {"implI": dict(pol="nextSend", pend="impl", pfail="TRUE", clearall="TRUE"),
       "implII": dict(pol="nextSend", pend="impl", pfail="TRUE", clearall="FALSE")}
for f3, f3n in [("FALSE", "strict"), ("TRUE", "fam3")]:
    for pn, pk in QAP.items():
        for cn, ck in P3C.items():
            fc(f"qa_{f3n}_{pn}_{cn}", r8="t4pp", doom="FALSE", pre="FALSE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1,
               fam3=f3, invs=Q3I, **pk, **ck)
        fc(f"qa_{f3n}_{pn}_p5", r8="t4pp", doom="FALSE", legacy="TRUE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1,
           h1="TRUE", p5="TRUE", fam3=f3, invs=Q3I, **pk)
    fc(f"qa_{f3n}_OPTsidehook_impl_side", r8="t4pp", doom="FALSE", pre="FALSE", gate="TRUE", p400="TRUE", neut="TRUE", msw=1,
       h1="TRUE", side="TRUE", fam3=f3, pol="nextSend", pend="impl", sidehook="TRUE", invs=Q3I)

print(len([f for f in os.listdir("cfg") if f.endswith(".cfg")]), "cfgs")

# ---- LatchReplace (LRS): pr75 v8, PROVISIONAL @726a9b94 (pending EL's final tip) --------------------
# who may write the backend nativeFormLatch under replace semantics: R-8.1a dormant carry, R1 resident share (R-lrs-r1
# routed fallback), P1 raw, D1 retry/overlay, F1/F2 fork barrier. "residual pin" rows are gate rows expecting V, so a fix
# that flips one shows as a verdict change.
LRB = dict(DORM='"carry"', SHARE='"routed"', P1='"raw"', D1='"fix"', FAIL="TRUE", STICKY="FALSE", RESTARTLOSS="FALSE",
           OVER="FALSE", LAG="FALSE", FORK="FALSE", BAR='"wait"', EXITEARLY="FALSE", XPULL="FALSE", REPOSTFAIL="FALSE", REGTIMEOUT="FALSE", REGERROWED="FALSE", HOLD=0, LANDMAX=99, REGCAS="FALSE", WAITEXP='"free"', INITSHAPE='"any"', EXITBOUND="FALSE", ADMIN='"off"', M1='"off"', FENCE='"high"', REGFENCE="TRUE", EXITCHK="FALSE", RECHECK="TRUE", NRWAKE="FALSE", NRBUMP="FALSE")
def lr_(tag, invs, hdr, **kw):
    c = dict(LRB); c.update(kw)
    for inv in invs:
        w(f"LRS_{tag}__{inv}", list(c.items()), ["TypeOK", inv], hdr=hdr.rstrip())
LRG = ["LatchHoldsUntilCut", "NoSilentLatchLoss", "RawKept", "SharePostsOnce"]
LRC = "PROVISIONAL v8: target code shape (726a9b94 + R-lrs-r1 routed share fallback): R-8.1a carry, R1 actor share, P1 raw, D1 retry+overlay"
lr_("code", LRG + ["W_NoForcedInactive", "W_NoOverForced", "W_NoRawRemote", "W_NoShare"], LRC)
lr_("codeSticky", LRG + ["W_NoUpgradeOwingDisk"], LRC + "; D1 retry may fail too", STICKY="TRUE")
lr_("over", LRG + ["W_NoForcedInactive", "W_NoOverForced"],
    "PROVISIONAL v8: R-8.1a over-latching (a stale-true remote carried verbatim) costs only the forced-Inactive witnesses", OVER="TRUE")
lr_("res_dormRace", ["LatchHoldsUntilCut", "W_NoRaceInFlight"],
    "residual pin (expected V; a fix flips it): PROVISIONAL v8: cross-machine GET-to-POST race of the dormant latch carry (latch_carry.rs:6-7), not closable client-side", DORM='"race"')
lr_("mut_dormDisk", ["LatchHoldsUntilCut", "RawKept"], "PROVISIONAL v8: model of pre-8b949531 code (dormant writer posts its disk latch)", DORM='"disk"')
lr_("mut_shareDisk", ["LatchHoldsUntilCut", "SharePostsOnce"],
    "PROVISIONAL v8: model of pre-c2a7d066 code (resident share posts the disk summary directly)", SHARE='"disk"')
lr_("mut_r1FallbackDisk", ["LatchHoldsUntilCut", "RawKept"],
    "PROVISIONAL v8: model of 726a9b94 code before R-lrs-r1: actor channel failure / no sync falls back to the direct disk share (share.rs:145-158 -> :113-124)",
    SHARE='"fallbackDisk"')
lr_("mut_p1Drop", ["RawKept"], "PROVISIONAL v8: model of pre-8ff127bc code (malformed remote latch dropped to None)", P1='"drop"')
lr_("mut_d1None", ["LatchHoldsUntilCut"], "PROVISIONAL v8: model of pre-726a9b94 code (failed latch disk write forgotten)", D1='"none"')
lr_("mut_d1NoRetry", ["LatchHoldsUntilCut"], "PROVISIONAL v8: mutant, D1 without the flush_pending retry", D1='"noRetry"')
lr_("mut_d1NoOverlay", ["LatchHoldsUntilCut"], "PROVISIONAL v8: mutant, D1 without the upgrade_to_writeback overlay (retry may fail)",
    D1='"noOverlay"', STICKY="TRUE")
lr_("res_d1RestartLoss", ["LatchHoldsUntilCut"],
    "residual pin (expected V; a fix flips it): PROVISIONAL v8: the D1 pending latch is in memory only; a restart after the exit retry also failed reads the stale disk (persisting it is later work)",
    STICKY="TRUE", RESTARTLOSS="TRUE")
lr_("res_asyncLag", ["LatchHoldsUntilCut"],
    "residual pin (expected V; a fix flips it): PROVISIONAL v8: v7 known residual, a pull inside the async push window", LAG="TRUE")
# F1/F2 fork barrier (C3 ef5b24cc; remote/fork_barrier.rs, sync.rs:208-243, fork.rs:121/:147)
LRF = "PROVISIONAL v8: F1/F2 fork child"
lr_("fork", ["ForkPutNotLast"] + LRG + ["W_NoLateRegistration", "W_NoRepost", "W_NoExit", "W_NoPutLastUnwritten", "PutLastUnwrittenSound", "PutLastUnwrittenExact", "FPNL_noGuard", "FPNL_noGuardOnlyHarmless"],
    LRF + ", code shape: fork_barrier wait + late-registration re-upsert + R-lrs-f1 (sync task stays alive until the late PUT resolves)", FORK="TRUE")
lr_("mut_forkNoBarrier", ["ForkPutNotLast", "LatchHoldsUntilCut", "FPNL_noGuardOnlyHarmless"],
    LRF + ", model of pre-ef5b24cc code: no barrier (F1/F2 red at 6f54f353)", FORK="TRUE", BAR='"none"')
lr_("mut_forkNoRepost", ["ForkPutNotLast", "LatchHoldsUntilCut", "FPNL_noGuardOnlyHarmless"],
    LRF + ", mutant: bounded wait without the late-PUT re-post (plan section 2 F, edit 1 dropped)", FORK="TRUE", BAR='"noRepost"')
lr_("mut_forkExitEarly", ["ForkPutNotLast", "LatchHoldsUntilCut", "FPNL_noGuardOnlyHarmless"],
    LRF + ", model of today's sync.rs:244 (pre R-lrs-f1): the child's sync task breaks on rx close while the late registration is pending, so the re-upsert never runs",
    FORK="TRUE", EXITEARLY="TRUE")
lr_("res_forkXPull", ["ForkPutNotLast", "LatchHoldsUntilCut"],
    "residual pin (expected V; a fix flips it): " + LRF + ": another machine pulls the child while the late registration is in flight; the barrier is process-local (fork_barrier.rs:20-21)",
    FORK="TRUE", XPULL="TRUE")
lr_("res_forkRepostFail", ["ForkPutNotLast", "LatchHoldsUntilCut"],
    "residual pin (expected V; a fix flips it): " + LRF + ": the late re-upsert fails and only warns (sync.rs:240); the copy-time latch stays until the next flush",
    FORK="TRUE", REPOSTFAIL="TRUE")
lr_("res_forkRegTimeout", ["ForkPutNotLast", "LatchHoldsUntilCut", "FPNL_noGuardOnlyHarmless"],
    "residual pin (expected V; a fix flips it): " + LRF + ", R-lrs-f1b: the registration is bounded only by the HTTP client's request timeout on the PUT, which releases the barrier; a PUT that timed out client-side can still land server-side later; checkpoint @86e281ba: plus S3/R-lrs-f1d (plan-only) the bounded FIFO-close wait expiring while the PUT is in flight (EXITBOUND)",
    FORK="TRUE", REGTIMEOUT="TRUE", EXITBOUND="TRUE")
# the same guard checks on the other fork shapes: sticky D1 retry, and with a foreign stale-true latch
lr_("forkSticky", ["ForkPutNotLast", "LatchHoldsUntilCut", "PutLastUnwrittenSound", "FPNL_noGuardOnlyHarmless"],
    LRF + ", code shape plus a sticky D1 retry (guard checks)", FORK="TRUE", STICKY="TRUE")
lr_("forkOver", ["ForkPutNotLast", "LatchHoldsUntilCut", "PutLastUnwrittenSound", "FPNL_noGuardOnlyHarmless"],
    LRF + ", code shape plus over-latching (guard checks)", FORK="TRUE", OVER="TRUE")
# ---- v8 checkpoint @86e281ba (HL steering: N5, S2) ----
lr_("res_localFallbackRace", ["LatchHoldsUntilCut", "W_NoRaceInFlight"],
    "residual pin (expected V; a fix flips it): v8 checkpoint @86e281ba: N5, the resident share fallback's latch_carry GET and POST straddle the draining sync task's last latch POST in the same process (share.rs:165-201 -> :117-146, latch_carry.rs:27-54)",
    SHARE='"routedRace"')
LRA = "v8 final @33ea6267: S2 resident rename/unpin"
lr_("codeAdmin", LRG, LRA + " code shape at 33ea6267 (dadfd09f): actor path when the actor took the message, else latch_carry; unreadable latch = error, no write (session_admin.rs:143-153/:177-213, :261-268/:283-321)", ADMIN='"routed"')
lr_("mut_adminDisk", ["LatchHoldsUntilCut"], LRA + " mutant: the closed-channel fallback posts the disk summary", ADMIN='"disk"')
# ---- M1 @6a0a2fa4 (gating): reattach while the displaced actor's exit flush can still post (persistence.rs:2947 -> :2265-2267 -> sync.rs:347-351 -> do_flush :177-216) ----
# premise: a superseded task that omits the metadata key leaves the backend value untouched (probe record HANDOFF-el-m1-probe.md in the harness-lab swarm/kp-int-hosted folder, session 66558f5b); see ci/manifest-notes.tsv
LRM = "M1 @6a0a2fa4: reattach, the superseded actor's exit flush"
lr_("m1Omit", LRG + ["W_NoSupPending", "W_NoStaleSup"], LRM + " omits the metadata key (code at 6a0a2fa4: do_flush takes Option, None omits the key, sync.rs:177-216; every superseded kind passes None); the backend keeps the stored metadata", M1='"omit"')
lr_("mut_m1SendValue", ["LatchHoldsUntilCut"], LRM + " mutant = code at 8e52a916 (the former residual pin LRS_res_m1StaleFlush, retired at 6a0a2fa4): the superseded flush still sends its metadata value", M1='"send"')
lr_("mut_m1SendNull", ["LatchHoldsUntilCut"], LRM + " mutant: the superseded flush still sends metadata, as null (the backend wipes)", M1='"null"')
# exploratory (not in the manifest): the fix sends null instead of omitting the key; all properties, to report what it violates
lr_("m1NullWipe", LRG, "EXPLORATORY: " + LRM + " sends metadata: null instead of omitting it; the backend wipes", M1='"null"')
# ---- M1 r6 shapes @6a0a2fa4 (gating): the superseded-actor fence, NewerExits, the late fork-registration re-upsert kind ----
LR6 = "M1 @6a0a2fa4: "
FZ = dict(M1='"fenced"')
lr_("m1FenceHigh", LRG + ["W_NoNewerExitPending"], LR6 + "the fence keys on a never-removed high-water generation (code at 6a0a2fa4, persistence.rs:4215-4263); the newer actor may exit with the superseded flush pending", FENCE='"high"', **FZ)
lr_("mut_m1FenceLive", ["LatchHoldsUntilCut", "NoSilentLatchLoss"], LR6 + "mutant = code at 8db470f2: the fence keys on the live registry entry (persistence.rs:4244-4255), so it flips back once the newer actor ends", FENCE='"live"', **FZ)
FK = dict(FORK="TRUE", **FZ)
lr_("m1RegFence", ["LatchHoldsUntilCut", "NoSilentLatchLoss", "ForkPutNotLast", "W_NoSupRepostPending"], LR6 + "fork child: the superseded task's late registration re-upsert (sync.rs:313-317, :322-323; the helper returns on None :236-238) is fenced, high-water fence", FENCE='"high"', REGFENCE="TRUE", **FK)
lr_("mut_m1RegUnfenced", ["LatchHoldsUntilCut", "NoSilentLatchLoss"], LR6 + "mutant = code at 8db470f2: the late registration re-upsert of a superseded fork child is not fenced", FENCE='"high"', REGFENCE="FALSE", **FK)
lr_("mut_m1RegLive", ["LatchHoldsUntilCut"], LR6 + "mutant: the late registration re-upsert is fenced but by the live-entry fence", FENCE='"live"', REGFENCE="TRUE", **FK)
# interaction with LRS_res_forkRegTimeout: the same residual shape (client timeout + EXITBOUND) with M1 fenced, both fences on
lr_("m1RegTimeoutFenced", ["ForkPutNotLast", "LatchHoldsUntilCut"], LR6 + "EXPLORATORY: the forkRegTimeout residual (REGTIMEOUT, EXITBOUND) together with the fenced M1 fork variant", FENCE='"high"', REGFENCE="TRUE", REGTIMEOUT="TRUE", EXITBOUND="TRUE", **FK)
# ---- M1 r7 shapes @6a0a2fa4 (gating): S-m1-6 exit-path pre-wait check, R-m1-n4b non-remote registration bump ----
LR7 = "M1 @6a0a2fa4: "
lr_("m1ExitRecheck", ["LatchHoldsUntilCut", "NoSilentLatchLoss", "ForkPutNotLast", "W_NoExitCheckArmed", "W_NoExitWaitReattach"],
    LR7 + "S-m1-6 code shape at 6a0a2fa4: the FIFO-close exit path checks superseded() before the wait and again after it, right before the PUT (sync.rs:255-264, :262); a reattach during the wait is fenced",
    FENCE='"high"', REGFENCE="TRUE", EXITCHK="TRUE", RECHECK="TRUE", **FK)
lr_("mut_m1ExitPreCheck", ["LatchHoldsUntilCut", "NoSilentLatchLoss", "ForkPutNotLast"],
    LR7 + "mutant = code at d06068c4 (sync.rs:318-319): only the pre-wait superseded() check on the FIFO-close exit path, a reattach during the wait does not stop the re-upsert",
    FENCE='"high"', REGFENCE="TRUE", EXITCHK="TRUE", RECHECK="FALSE", **FK)
lr_("m1WakeFixed", ["LatchHoldsUntilCut", "NoSilentLatchLoss", "LiveNeverFenced", "W_NoLivePostAfterWake"],
    LR7 + "R-m1-n4b code shape at 6a0a2fa4: a subagent wake (no RemoteSync) registers via register_legacy_sync_without_remote and does not bump the high-water (persistence.rs:3469, :4276-4281); only new and load_light bump (:3333, :3614), so the live resident actor still posts",
    FENCE='"high"', NRWAKE="TRUE", NRBUMP="FALSE", **FZ)
lr_("mut_m1WakeBump", ["LiveNeverFenced", "LatchHoldsUntilCut", "NoSilentLatchLoss"],
    LR7 + "mutant = code at d06068c4 (persistence.rs:3469-3470, :4265-4288 as of that commit): the non-remote wake registration bumps the high-water and fences the live resident actor for good",
    FENCE='"high"', NRWAKE="TRUE", NRBUMP="TRUE", **FZ)
# ---- v8 r5 EXPLORATORY (not in the manifest, not gating until HL rules on reg-timeout) ------------------------------
# Baseline (gating pin): LRS_res_forkRegTimeout, WAITEXP=free. The variants are evaluated under the two wait/timeout orderings:
#   _wE  WAITEXP=early: the code, REGISTRATION_WAIT 5s expires before the 30s client timeout (fork_barrier.rs:18, client.rs:57/:499)
#   _wN  WAITEXP=never: REGISTRATION_WAIT raised beyond the client timeout + HOLD, so the barrier can still be held at the PUT error
# (a) RegErrOwed, (b) RegErrHold (HOLD steps; LANDMAX = the PUT lands within that many steps or never), CAS = hypothetical
LRX = "EXPLORATORY v8 r5 (not gating): " + LRF + ", reg-PUT client timeout: "
XP = ["ForkPutNotLast", "LatchHoldsUntilCut"]
for wt, wx in (("wE", "early"), ("wN", "never")):
    W = f' [WAITEXP={wx}] '
    kw = dict(FORK="TRUE", REGTIMEOUT="TRUE", WAITEXP=f'"{wx}"')
    lr_(f"forkRegBase_{wt}", XP, LRX + "baseline (= LRS_res_forkRegTimeout at r5, before EXITBOUND)" + W, **kw)
    lr_(f"forkRegErrOwed_{wt}", XP, LRX + "(a) the guard sets the re-upsert owed on a PUT error" + W, REGERROWED="TRUE", **kw)
    for h in (1, 2):
        lr_(f"forkRegErrHold_h{h}_{wt}", XP, LRX + f"(b) barrier held HOLD={h} more steps, then released as in (a); the PUT may land any later time" + W, REGERROWED="TRUE", HOLD=h, **kw)
    for h, l in ((1, 1), (2, 1), (2, 2)):
        lr_(f"forkRegErrHold_h{h}_land{l}_{wt}", XP, LRX + f"(b) HOLD={h}, and the PUT lands within {l} steps or never (assumption; safe iff HOLD > LANDMAX)" + W, REGERROWED="TRUE", HOLD=h, LANDMAX=l, **kw)
lr_("forkExitBoundOnly", XP, LRX.replace("reg-PUT client timeout: ", "") + "S3/R-lrs-f1d alone: the bounded FIFO-close wait expires while the PUT is in flight (no client timeout modeled)", FORK="TRUE", EXITBOUND="TRUE")
lr_("forkRegCAS", XP, LRX + "HYPOTHETICAL conditional registration PUT (If-Match): a late land after the child wrote is rejected. Reality: the client has no conditional write and backend CAS is unknown", FORK="TRUE", REGTIMEOUT="TRUE", REGCAS="TRUE")
lr_("forkRegCAS_noBarrier", XP, LRX + "HYPOTHETICAL conditional registration PUT, and no barrier at all", FORK="TRUE", REGTIMEOUT="TRUE", REGCAS="TRUE", BAR='"none"')
