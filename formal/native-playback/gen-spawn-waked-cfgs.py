#!/usr/bin/env python3
"""SpawnWakeD cfgs (5b3d0d73, 46632f99 defer): ABORT defer x AUTH x IFAIL x ILATE x WFIELDS x RAW x CREJ;
FLUSHOK, CRASH TRUE, APPEND FALSE (code)."""
import os
os.chdir(os.path.dirname(os.path.abspath(__file__)))
rows = []
for au in ["none", "head", "cmp"]:
    for f in range(32):
        ifl, il, wf, raw, cr = [(f >> i) & 1 for i in range(5)]
        b = lambda x: str(bool(x)).upper()
        cs = f'ABORT = "defer" AUTH = "{au}" APPEND = FALSE IFAIL = {b(ifl)} FLUSHOK = TRUE CRASH = TRUE RAW = {b(raw)} ILATE = {b(il)} WFIELDS = {b(wf)} CREJ = {b(cr)}'
        for chk in ["NoLostUpdate", "NoWedge", "NoResurrect", "NoTranscriptLoss", "AbortHistoryEquivalent", "SummaryAgree", "NoUnpublishedPrefix", "WakeSettles"]:
            n = f"SWD_{au}_if{ifl}_il{il}_wf{wf}_raw{raw}_cr{cr}__{chk}"
            kind = "PROPERTY" if chk == "WakeSettles" else "INVARIANT"
            open(f"cfg/{n}.cfg", "w").write(f"SPECIFICATION Spec\nCONSTANTS {cs}\n{kind} {chk}\nCHECK_DEADLOCK FALSE\n")
            rows.append(n)
open("spawn-waked-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
