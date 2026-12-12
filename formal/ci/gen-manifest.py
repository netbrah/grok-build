#!/usr/bin/env python3
"""Propose formal/ci/manifest.tsv rows from the committed TLC receipts.

Reads every formal/native-playback/logs/**/*.tsv receipt, keeps rows whose verdict is the
same in every receipt, whose cfg exists in cfg/ or cfg-reuse/, and whose module .tla exists,
then picks per module:
  fast: up to 2 P rows and 1 V row with distinct <= FAST_MAX (smallest first, distinct invariants)
  deep: up to DEEP_P P rows and DEEP_V V rows with distinct <= DEEP_MAX, spread over sizes
Rows listed in manifest-exclude.tsv (name<TAB>reason) are skipped. Output on stdout:
  model  cfg  expect  tier  distinct  [residual]
Residual pins are named LRS_res_*; every such V row (distinct <= FAST_MAX) is always kept in the fast tier and gets the
column 6 label "residual pin" derived from the name (check-residual.py enforces it).
`distinct` is the receipt's distinct-state count for P rows (the gate checks it; '-' skips).
usage: ./gen-manifest.py > manifest.tsv
"""
import collections, glob, os, re, sys

FAST_MAX, DEEP_MAX, DEEP_P, DEEP_V = 20000, 400000, 8, 6
here = os.path.dirname(os.path.abspath(__file__))
np_dir = os.path.join(here, '..', 'native-playback')
PREFIX = {'NP': 'NativePlayback', 'SHR': 'StaleHistoryRetry', 'SA': 'SiteAgreement', 'RT': 'R23Turn',
          'FL': 'FormLatch', 'FC': 'CipherSwitch', 'OH': 'OwnerHelper', 'SW': 'SettleWait',
          'SWK': 'SpawnWake1', 'SWK2': 'SpawnWake', 'LRS': 'LatchReplace'}


def verdict(res):
    if re.search(r'No error|^pass$|^P$|^hold$', res, re.I):
        return 'P'
    if re.search(r'violated|is equal to FALSE|^V$', res, re.I):
        return 'V'
    return None


def num(x):
    try:
        return int(str(x).replace(',', ''))
    except ValueError:
        return None


def receipts():
    for f in sorted(glob.glob(os.path.join(np_dir, 'logs', '**', '*.tsv'), recursive=True)):
        if ('/pr117-review/' in f or '/pr124-review/' in f) and not f.endswith('summary-review.tsv'):
            continue  # pack rows use pack-local models under pr117/, not cfg/
        lines = [l.rstrip('\n').split('\t') for l in open(f, errors='replace') if l.strip()]
        if not lines:
            continue
        h = lines[0]
        if 'name' in h:
            ix = {k: i for i, k in enumerate(h)}
            if 'module_or_kind' in ix:
                ix['module'] = ix['module_or_kind']
            dk = 'depth' if 'depth' in ix else 'depth_or_trace'
            for r in lines[1:]:
                try:
                    yield (r[ix['name']], r[ix['module']] if 'module' in ix else '', verdict(r[ix['result']]),
                           num(r[ix['distinct']]))
                except (KeyError, IndexError):
                    continue
        else:  # name exit result gen/dist/depth
            for r in lines:
                gdd = r[-1].split('/')
                if len(r) >= 4 and len(gdd) == 3:
                    yield r[0], '', verdict(r[2]), num(gdd[1])


def module_of(name, mod):
    if name.startswith('SR_f1_'):
        return 'StripRetry'
    if name.startswith('SR_f2_'):
        return 'ReplayCutover'
    return mod or PREFIX.get(name.split('_')[0])


def main():
    excl = set()
    ex = os.path.join(here, 'manifest-exclude.tsv')
    if os.path.exists(ex):
        excl = {l.split('\t')[0] for l in open(ex) if l.strip() and not l.startswith('#')}
    c = collections.defaultdict(lambda: [set(), set(), set(), set()])
    for name, mod, v, d in receipts():
        if v is None or d is None:
            continue
        c[name][0].add(v); c[name][2].add(d)
        if mod:
            c[name][1].add(mod)  # explicit module column wins over the name prefix
        elif module_of(name, ''):
            c[name][3].add(module_of(name, ''))
    rows = []
    for name, (vs, ms, ds, pms) in c.items():
        ms = ms or pms
        if len(vs) != 1 or len(ms) != 1 or name in excl:
            continue
        v, m = next(iter(vs)), next(iter(ms))
        cfg = next((f'{d}/{name}.cfg' for d in ('cfg', 'cfg-reuse')
                    if os.path.exists(os.path.join(np_dir, d, name + '.cfg'))), None)
        if not cfg or not os.path.exists(os.path.join(np_dir, 'spec', m + '.tla')):
            continue
        d = max(ds)
        if v == 'P' and len(ds) != 1:
            continue  # P counts are exact; disagreeing receipts mean the model moved
        rows.append((m, name, cfg, v, d))
    by = collections.defaultdict(list)
    for r in rows:
        by[r[0]].append(r)

    def pick(rs, k, cap, spread):
        rs = sorted([r for r in rs if r[4] <= cap], key=lambda r: (r[4], r[1]))
        out, seen = [], set()
        pool = rs
        if spread and len(rs) > k:
            step = (len(rs) - 1) / max(k - 1, 1)
            pool = [rs[round(i * step)] for i in range(k)] + rs
        for r in pool:
            inv = r[1].split('__')[-1]
            if inv in seen or r in out:
                continue
            out.append(r); seen.add(inv)
            if len(out) == k:
                break
        return out

    print('model\tcfg\texpect\ttier\tdistinct\tresidual')
    for m in sorted(by):
        P = [r for r in by[m] if r[3] == 'P']; V = [r for r in by[m] if r[3] == 'V']
        fast = pick(P, 2, FAST_MAX, False) + pick(V, 1, FAST_MAX, False)
        fast += [r for r in V if r[1].startswith('LRS_res_') and r[4] <= FAST_MAX and r not in fast]
        deep = [r for r in pick(P, DEEP_P, DEEP_MAX, True) + pick(V, DEEP_V, DEEP_MAX, True) if r not in fast]
        for tier, rs in (('fast', fast), ('deep', deep)):
            for (mm, name, cfg, v, d) in rs:
                res = '\tresidual pin' if name.startswith('LRS_res_') else ''
                print(f"{mm}\t{cfg}\t{v}\t{tier}\t{d if v == 'P' else '-'}{res}")


if __name__ == '__main__':
    sys.exit(main())
