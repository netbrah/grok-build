#!/usr/bin/env python3
"""Vacuity sweep (playbook rule: every gated invariant has a gated negative).

For each (module, invariant) with a P row in manifest.tsv, look for a V row in manifest.tsv
whose cfg names the same invariant in the same module family (the module itself or a
mutant module whose name starts with it, e.g. FormLatchNoGate for FormLatch).
Missing ones are matched against the committed receipts (same filters as gen-manifest.py):
  ADD   <manifest row>   a consistent V receipt exists; the row is printed ready to append
  GAP   module invariant no V receipt anywhere for that invariant (needs a mutant/negative)
usage: ./vacuity-sweep.py [--rows]   (--rows prints only the ADD rows, tab-separated)
"""
import collections, importlib.util, os, sys

here = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location('gm', os.path.join(here, 'gen-manifest.py'))
gm = importlib.util.module_from_spec(spec); spec.loader.exec_module(gm)
np_dir = gm.np_dir


def inv(cfg):
    return os.path.basename(cfg)[:-4].split('__')[-1]


def main():
    rows = [l.rstrip('\n').split('\t') for l in open(os.path.join(here, 'manifest.tsv'))][1:]
    pos = {(r[0], inv(r[1])) for r in rows if r[2] == 'P'}
    neg = {(r[0], inv(r[1])) for r in rows if r[2] == 'V'}
    fam = lambda m, n: n == m or n.startswith(m)
    c = collections.defaultdict(lambda: [set(), set(), set()])
    for name, mod, v, d in gm.receipts():
        if v is None or d is None:
            continue
        m = gm.module_of(name, mod)
        c[name][0].add(v); c[name][1].add(m); c[name][2].add(d)
    cand = collections.defaultdict(list)
    for name, (vs, ms, ds) in c.items():
        if vs != {'V'} or len(ms) != 1 or '__' not in name:
            continue
        m = next(iter(ms))
        cfg = next((f'{d}/{name}.cfg' for d in ('cfg', 'cfg-reuse')
                    if os.path.exists(os.path.join(np_dir, d, name + '.cfg'))), None)
        if cfg and m and os.path.exists(os.path.join(np_dir, 'spec', m + '.tla')):
            cand[name.split('__')[-1]].append((max(ds), m, cfg))
    add, gap = [], []
    for (m, i) in sorted(pos):
        if any(fam(m, n) and j == i for (n, j) in neg):
            continue
        hits = sorted(x for x in cand.get(i, []) if fam(m, x[1]))
        if hits:
            d, mm, cfg = hits[0]
            add.append(f"{mm}\t{cfg}\tV\t{'fast' if d <= gm.FAST_MAX else 'deep'}\t-")
        else:
            gap.append(f"{m}\t{i}")
    if '--rows' in sys.argv:
        print('\n'.join(add)); return 0
    for a in add: print('ADD\t' + a)
    for g in gap: print('GAP\t' + g)
    print(f'# {len(pos)} gated P invariants, {len(add)} ADD, {len(gap)} GAP', file=sys.stderr)


if __name__ == '__main__':
    sys.exit(main())
