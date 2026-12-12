#!/usr/bin/env python3
"""Residual-pin label check for formal/ci/manifest.tsv.

A residual pin is a gate row that must stay V (a fix flips it, which shows as a verdict change).
The name carries the label: LatchReplace cfgs named LRS_res_* are residual pins. Column 6 of a manifest
row ("residual pin") is kept as redundancy and must agree with the name.
Fails (exit 1) if an LRS_res_* row does not expect V, if column 6 labels a row that is not LRS_res_*,
or if an LRS_res_* row lacks the column 6 label. usage: check-residual.py [manifest.tsv]
"""
import os, sys

LABEL = 'residual pin'


def is_res(cfg):
    return os.path.basename(cfg).startswith('LRS_res_')


def check(rows):
    bad = []
    for r in rows:
        cfg, expect = r[1], r[2]
        lab = len(r) > 5 and r[5] == LABEL
        if is_res(cfg) and expect != 'V':
            bad.append(f'{cfg}: LRS_res_* must expect V, manifest says {expect}')
        if is_res(cfg) and not lab:
            bad.append(f'{cfg}: LRS_res_* row lacks the "{LABEL}" column')
        if lab and not is_res(cfg):
            bad.append(f'{cfg}: labeled "{LABEL}" but the name is not LRS_res_*')
        if len(r) > 5 and r[5] not in ('', LABEL):
            bad.append(f'{cfg}: unknown column 6 {r[5]!r}')
    return bad


def main(argv):
    path = argv[1] if len(argv) > 1 else os.path.join(os.path.dirname(os.path.abspath(__file__)), 'manifest.tsv')
    rows = [l.rstrip('\n').split('\t') for l in open(path) if l.strip()][1:]
    bad = check(rows)
    n = sum(1 for r in rows if is_res(r[1]))
    for b in bad:
        print('FAIL', b)
    print(f'residual-check: {n} residual pin rows, {len(bad)} problems')
    return 1 if bad else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv))
