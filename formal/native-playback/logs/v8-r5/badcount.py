#!/usr/bin/env python3
r"""badcount.py CFGSTEM... : for each LRS cfg (any one property file of the shape, e.g. LRS_res_forkRegTimeout__LatchHoldsUntilCut) and each
INITSHAPE (any N0 N1 F0 T1), run TLC (CI jar) with INVARIANTS TypeOK and -dump, then count the distinct reachable states that violate
LHUC (escaped), FPNL (lastReg /\ childWrote /\ ~repost) and either. Output TSV: stem shape total distinct lhuc_bad fpnl_bad either_bad, then the same distinct/lhuc/fpnl/either counts projected onto the state without the clocks tt and held (the HOLD bookkeeping)."""
import re, subprocess, sys, os, tempfile, concurrent.futures as cf
NP = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '..'))
JAR = os.environ.get('TLA2TOOLS', 'tools/tla2tools.jar')
def run(job):
    stem, shape = job
    d = tempfile.mkdtemp(prefix='bc')
    cfg = open(f'{NP}/cfg/{stem}.cfg').read()
    cfg = re.sub(r'^INVARIANTS.*$', 'INVARIANTS TypeOK', cfg, flags=re.M)
    cfg = re.sub(r'INITSHAPE = ".*"', f'INITSHAPE = "{shape}"', cfg)
    open(f'{d}/x.cfg', 'w').write(cfg)
    out = subprocess.run(['java', '-Xmx2g', '-XX:+UseParallelGC', '-cp', JAR, 'tlc2.TLC', '-workers', '1', '-dump', f'{d}/d.dump',
                          '-metadir', f'{d}/m', '-config', f'{d}/x.cfg', f'{NP}/spec/LatchReplace.tla'], capture_output=True, text=True, cwd=d).stdout
    m = re.search(r'([\d,]+) states generated, ([\d,]+) distinct', out)
    gen, dist = (m.group(1).replace(',', ''), m.group(2).replace(',', '')) if m else ('?', '0')
    lh = fp = ei = 0
    P = set(); PL = set(); PF = set(); PE = set()
    if os.path.exists(f'{d}/d.dump'):
        for blk in open(f'{d}/d.dump').read().split('State ')[1:]:
            v = dict(re.findall(r'/\\ (\w+) = (.*)', blk))
            a = v['escaped'] == 'TRUE'
            b = v['lastReg'] == 'TRUE' and v['childWrote'] == 'TRUE' and v['repost'] == 'FALSE'
            lh += a; fp += b; ei += (a or b)
            k = tuple(sorted((x, y) for x, y in v.items() if x not in ('tt', 'held')))
            P.add(k)
            if a: PL.add(k)
            if b: PF.add(k)
            if a or b: PE.add(k)
    subprocess.run(['rm', '-rf', d])
    return (stem, shape, gen, dist, lh, fp, ei, len(P), len(PL), len(PF), len(PE))
if __name__ == '__main__':
    jobs = [(s, sh) for s in sys.argv[1:] for sh in ('any', 'N0', 'N1', 'F0', 'T1')]
    with cf.ThreadPoolExecutor(8) as ex:
        for r in sorted(ex.map(run, jobs)):
            print('\t'.join(map(str, r)), flush=True)
