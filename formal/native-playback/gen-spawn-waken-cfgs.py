#!/usr/bin/env python3
"""SWN_* cfgs for SpawnWakeN (Ruling A recheck, 78146120c): ABORT=defer, APPEND=FALSE, FLUSHOK=TRUE,
CRASH=TRUE; AUTH x IFAIL x ILATE x WFIELDS x RAW x CREJ x RECOUNT x {CountAgree, Safety}."""
import itertools, os
here = os.path.dirname(os.path.abspath(__file__))
root = here
B = lambda x: "TRUE" if x else "FALSE"
rows = []
for auth in ["none", "head", "cmp"]:
    for if_, il, wf, raw, cr, rc in itertools.product([0, 1], repeat=6):
        for chk in ["CountAgree", "Safety"]:
            name = f"SWN_{auth}_if{if_}_il{il}_wf{wf}_raw{raw}_cr{cr}_rc{rc}__{chk}"
            with open(os.path.join(root, "cfg", name + ".cfg"), "w") as f:
                f.write(f'SPECIFICATION Spec\nCONSTANTS ABORT = "defer" AUTH = "{auth}" APPEND = FALSE '
                        f'IFAIL = {B(if_)} FLUSHOK = TRUE CRASH = TRUE RAW = {B(raw)} ILATE = {B(il)} '
                        f'WFIELDS = {B(wf)} CREJ = {B(cr)} RECOUNT = {B(rc)}\n'
                        f'INVARIANT TypeOK\nINVARIANT {chk}\nCHECK_DEADLOCK FALSE\n')
            rows.append(f"SpawnWakeN {name}")
with open(os.path.join(root, "batch-78-swn.txt"), "w") as f:
    f.write("\n".join(rows) + "\n")
print(len(rows))
