#!/usr/bin/env python3
"""n17 (ii) re-pin @5c15c6b1, q2 @79586189: one-property cfgs for BootReject (BRJ_), BootLate (BL_), Q5Wedge (Q5W_).
Gating rows and their expectations are in formal/ci/manifest.tsv; why each is a code shape, a mutant,
a q2 pin or a witness is in formal/ci/manifest-notes.tsv. usage: ./gen-n17ii-cfgs.py (writes cfg/)."""
import os
cfg = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'cfg')
ACT = {'FlagClears', 'I5', 'Live', 'CompletedKept', 'NoCommitOverReject', 'WriteResolves', 'PassEnds', 'Progress',
       'AttrSafe', 'W_OtherOmit', 'W_UncapOmit', 'W_MixedRefused'}
def w(name, spec, consts, prop, extra=''):
    kw = 'PROPERTY' if prop in ACT else 'INVARIANT'
    with open(os.path.join(cfg, name + '.cfg'), 'w') as f:
        f.write(f'SPECIFICATION {spec}\nCONSTANTS {consts}\n{extra}{kw} {prop}\n')
def br(mut='none', two='FALSE', sw='TRUE'):
    return f'K = {{1, 2}} MUT = "{mut}" TWO = {two} SWITCH = {sw} MaxGen = 6'
# BootReject: code shape (one process, and a second process beside a live one)
for p in ['I1', 'I2', 'I2b', 'I6', 'NoStaleWrite', 'SafeRefuse', 'NoOrphanRefusal', 'CompletedKept']:
    w(f'BRJ_fix__{p}', 'FairSpec', br(), p)
for p in ['I2', 'I2b', 'I6', 'NoStaleWrite', 'SafeRefuse', 'CompletedKept']:
    w(f'BRJ_fix2p__{p}', 'FairSpec', br(two='TRUE'), p)
for mut, two, p in [('noPass', 'FALSE', 'I1'), ('noPass', 'FALSE', 'NoOrphanRefusal'), ('noAbandon', 'FALSE', 'I2b'),
                    ('notIdempotent', 'FALSE', 'I2'), ('rescan', 'FALSE', 'I2'), ('staleBoot', 'FALSE', 'NoStaleWrite'),
                    ('stickyOnFail', 'TRUE', 'I6'), ('toCommitted', 'FALSE', 'SafeRefuse'),
                    ('abandonAny', 'FALSE', 'CompletedKept')]:
    w(f'BRJ_mut_{mut}__{p}', 'FairSpec', br(mut, two), p)
w('BRJ_statusquo__StatusQuoWedge', 'Spec', br(sw='FALSE'), 'StatusQuoWedge')
for p in ['W_OrphanRejected', 'W_RejectedCompleted', 'W_RejectedAbandoned']:
    w(f'BRJ_wit__{p}', 'Spec', br(), p)
w('BRJ_wit2p__W_LiveResolveRefused', 'Spec', br(two='TRUE'), 'W_LiveResolveRefused')
# BootLate: code shape @79586189 (q2 shipped: MUT "q2" = bootstrap pass, production switch
# NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE = true; "q2r" = the pass at owner registration, switch off)
def bl(shape, lc, mut='q2', k='{1}'):
    return f'K = {k} SHAPE = "{shape}" LC = {lc} MUT = "{mut}" MaxW = 6'
C = 'CONSTRAINT ShapeOK\n'
P4 = ['NoStaleOverwrite', 'I6', 'NoSilentDivergence', 'NoLagRead']
SH = [(sh, lc) for sh in ['acked', 'unacked'] for lc in ['TRUE', 'FALSE']]
for sh, lc in SH:
    t = f'{sh}_lc{lc[0]}'
    for p in P4:
        w(f'BL_{t}__{p}', 'Spec', bl(sh, lc), p, C)
        w(f'BL_q2r_{t}__{p}', 'Spec', bl(sh, lc, 'q2r'), p, C)
    w(f'BL_{t}__FlagClears', 'FairSpec', bl(sh, lc), 'FlagClears', C)
    w(f'BL_q2r_{t}__FlagClears', 'FairSpec', bl(sh, lc, 'q2r'), 'FlagClears', C)
    # the q2 bug @5c15c6b1 (no reload) kept as a mutant: the rows that were V there
    for p in (['I6'] if lc == 'TRUE' else ['NoSilentDivergence', 'NoLagRead']):
        w(f'BL_mut_noReload_{t}__{p}', 'Spec', bl(sh, lc, 'none'), p, C)
    # apex item 6: capture does not refuse / cancel does not hold while the flag is set (K2: a non-orphan key)
    for m in ['capNoRefuse', 'cancelNoHold']:
        w(f'BL_mut_{m}_{t}_K2__I6', 'Spec', bl(sh, lc, f'q2_{m}', '{1, 2}'), 'I6', C)
        w(f'BL_mut_q2r_{m}_{t}_K2__I6', 'Spec', bl(sh, lc, f'q2r_{m}', '{1, 2}'), 'I6', C)
    w(f'BL_mut_noClear_{t}__FlagClears', 'FairSpec', bl(sh, lc, 'q2_noClear'), 'FlagClears', C)
w('BL_unacked_lcT_K2__NoStaleOverwrite', 'Spec', bl('unacked', 'TRUE', k='{1, 2}'), 'NoStaleOverwrite', C)
w('BL_mut_noCAS__NoStaleOverwrite', 'Spec', bl('unacked', 'TRUE', 'noCAS'), 'NoStaleOverwrite', C)
w('BL_wit_q2r_unacked_lcT__W_WriteWhileFlag', 'Spec', bl('unacked', 'TRUE', 'q2r'), 'W_WriteWhileFlag', C)
# Q5Wedge: ii + boot (WIDE, OMIT, BOOT) with and without JOIN / UNCAP
def q(j, u, wide='TRUE', narrow='FALSE', own='FALSE', mixed='FALSE'):
    return (f'OMIT = TRUE BOOT = TRUE FALLBACK = FALSE STRIPLIVE = FALSE JOIN = {j} NARROW = {narrow} WIDE = {wide} '
            f'UNCAP = {u} OWNNOENTRY = {own} MIXED = {mixed} MaxCrash = 1 MaxCompact = 1')
T = 'INVARIANT TypeOK\n'
for j in ['TRUE', 'FALSE']:
    for u in ['FALSE', 'TRUE']:
        tag = f'J{j[0]}' + ('_uncap' if u == 'TRUE' else '')
        for p in ['Progress', 'NoRefuseAfterOmit']:
            w(f'Q5W_wAboot_{tag}__{p}', 'FairCompactSpec', q(j, u), p, T)
        for p in ['Progress', 'NoRefuseAfterOmit']:
            w(f'Q5W_mx_wAboot_{tag}__{p}', 'FairCompactSpec', q(j, u, mixed='TRUE'), p, T)
    for p in ['Progress', 'NoRefuseAfterOmit']:
        w(f'Q5W_mut_nAboot_J{j[0]}_uncap__{p}', 'FairCompactSpec', q(j, 'TRUE', wide='FALSE', narrow='TRUE'), p, T)
    w(f'Q5W_own_wAboot_J{j[0]}_uncap__AttrSafe', 'FairCompactSpec', q(j, 'TRUE', own='TRUE'), 'AttrSafe', T)
    w(f'Q5W_wAboot_J{j[0]}_uncap__AttrSafe', 'FairCompactSpec', q(j, 'TRUE'), 'AttrSafe', T)
for p in ['W_Omit', 'W_Refused', 'W_Continue', 'W_OtherOmit', 'W_UncapOmit']:
    w(f'Q5W_wit__{p}', 'FairCompactSpec', q('TRUE', 'TRUE'), p, T)
w('Q5W_wit_mx__W_MixedRefused', 'FairCompactSpec', q('FALSE', 'FALSE', mixed='TRUE'), 'W_MixedRefused', T)
