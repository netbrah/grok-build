#!/usr/bin/env python3
"""SPZ_* cfgs for SpawnPrefixZ (ruling B recheck, 78146120c): LEGACY x KIND x DRIFT x LANDED x MEMX x 7 checks."""
import itertools, os
root = os.path.dirname(os.path.abspath(__file__))
B = lambda x: "TRUE" if x else "FALSE"
CHECKS = ["ObsEquiv", "NoForeignPrefix", "AnyInitNow", "NoForeignPrefixAny", "NoUnpublishedPrefix", "SysObsEquiv", "RemObsEquiv"]
rows = []
for leg, kind, dr, ld, mx in itertools.product([0, 1], ["sub", "inter"], [0, 1], [0, 1], [0, 1]):
    for chk in CHECKS:
        name = f"SPZ_leg{'TF'[1-leg]}_{kind}_dr{'TF'[1-dr]}_ld{'TF'[1-ld]}_mx{'TF'[1-mx]}__{chk}"
        with open(os.path.join(root, "cfg", name + ".cfg"), "w") as f:
            f.write(f'SPECIFICATION Spec\nCONSTANTS LEGACY = {B(leg)} KIND = "{kind}" DRIFT = {B(dr)} '
                    f'LANDED = {B(ld)} MEMX = {B(mx)}\nINVARIANT TypeOK\nINVARIANT {chk}\nCHECK_DEADLOCK FALSE\n')
        rows.append(f"SpawnPrefixZ {name}")
with open(os.path.join(root, "batch-78-spz.txt"), "w") as f:
    f.write("\n".join(rows) + "\n")
print(len(rows))
