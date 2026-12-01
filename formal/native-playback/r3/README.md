# FOR-8 round 3

- `AbandonedCancel.tla`: item A, kp-port-b cancel. options base/opt1/opt2/opt3 (apex add30) x cancel transition (FLIP), write order (ORDER h|k), load-time pass (LOADPASS), crash/reload, echo/late/no-text adversaries. cfgs from `gen-cfgs.py` (448). receipt `logs/summary-r3A.tsv` (cfg, P/V, generated, distinct, depth, trace length, finished). shortest traces `traces-r3A.txt`.
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel <tag> 'AC_*'` (one cfg at a time behind mem-guard, -Xmx1200m, -workers 1, -deadlock; `SKIPDONE=1` resumes).
- `../spec/CipherSwitchR3.tla`: items C and D. a copy of CipherSwitch.tla@e35c0ef2 (unchanged) with IMPL r2|nmclr|retry, FAILMAX, FKINDS, COMPACT, CFAIL and the unacked bit. cfgs from `gen-cfgs-cd.py` (built from the r2 `../cfg/FC_qa_*` cfgs), runner `run-cd.sh`. receipt `logs/summary-r3CD.tsv`.
- run: `./gen-cfgs-cd.py && ./run-cd.sh CipherSwitchR3 <tag> 'R3_*'`.

## item E: PR #25 @35ee7192 (base c5cb35a7), impl-faithful

- new constants (neutral in every pre-E cfg: INACT FALSE, SWITCHW TRUE, KFAIL FALSE; the 16 `AC_allk_rep_opt3__*` rows re-run identical, `logs/summary-r3Ereg.tsv`):
  - INACT: the cancelled turn's bound build may be Inactive, next send Selected.
  - SWITCHW: `NATIVE_CANCEL_TRANSITION_WRITES_IN_INACTIVE` (persistence.rs:154, default false). false + Inactive cancel = no write and no in-memory flip (mutations.rs:736-739).
  - KFAIL: the queued checkpoint write may fail. memory stays flipped (mutations.rs:775), `native.unavailable` is set at settle (:794-805) and is in-memory only, so in-process Selected sends refuse (`act = "unav"`, ReadNativeHistory Err at actor/mod.rs:532-533) until restart.
- fixed by the PR: OPTION opt3 (native_search_history.rs:863-904, :925-933), FLIP, ORDER k (durable-ordered, see below), LOADPASS repaired (actor/state.rs:230-253, mutations.rs:780-790, called at :183 and actor/mod.rs:1081). CRASH ECHO LATE NOTEXT all on.
- durable order: the h write cannot land before k. both go on one unbounded mpsc (xai-grok-shell session/chat_persistence.rs:82,:115). one consumer loop handles them one at a time (session/persistence.rs:2124). the generation write runs flush_and_sync, then writes with a file+dir fsync and an atomic replace (storage/jsonl/mod.rs:2464+, :2575-2590), before ReplaceChatHistory (:2231) is dequeued. ORDER k is exact, and nothing in the window needs modelling. the one gap left is k failing while h still lands (KFAIL).
- cfgs `AC_pr25_{sel,inact_nw,inact_w,kfail,inact_w_kfail}__<inv>` (85), receipt `logs/summary-r3E.tsv`, traces `traces-r3E.txt` (via `./trace-compact.py`).
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel r3E 'AC_pr25_*'`.

## item F: apex add31 (provenance stamp + marked load pass)

- design level (vs add31 @97a1c20). new constants:
  - BR: the write_native_cancel branch at cancel, ok|U|N|B|D.
  - STAMP: off|gated|always.
  - LOADPASS marked.
  - MUT: keepstamp|textstamp mutants.
  - MAXCRASH.
  - LATEPOST: no late real result after a reload in F rows.
- cfgs `AC_F_{rep,mg,ma}_{sel,inact_w,inact_nw}_{ok,U,N,B,D}`, `AC_F_*_kfail_ok`, `AC_Fmut_*`. receipt `logs/summary-r3F.tsv`, traces `traces-r3F.txt`.
- impl-faithful vs PR #25 @0afcd5ce. new constants:
  - LOADSTAMP: load-time stamp only under the switch, actor/state.rs:233-234.
  - LFAIL: the load pass's own write fails, and load_repaired is cleared anyway (mutations.rs:796-801).
  - FULLW: a later full-history write carries the in-memory stamps (compaction stubs keep `repair`, compaction_utils.rs:589,:684).
  - COMPACTDROP: mutant.
- cfgs `AC_pr25b_*`, `AC_pr25bmut_cdrop_*`, `AC_pr25bfix_loadstamp_*` (stamp at load regardless of the switch). receipt `logs/summary-r3B.tsv`, traces `traces-r3B.txt`. `./summarize-f.py <summary>` prints one line per row.
- every new constant is neutral in older cfgs. AC_pr25_* re-ran identical to r3E, and sampled F rows re-ran identical.
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel r3B 'AC_pr25b*'` (design: `./run.sh AbandonedCancel r3F 'AC_F*'`).

## item G: PR #25 @8cbf6bf0 (ff dde7b6cc, ff 0afcd5ce), impl-faithful

- new constants, neutral in every older cfg (LQUEUE FALSE, LUNAV FALSE, REGSTAMP queued, LATEKEEP FALSE, REGSPLIT FALSE, REGREFUSE FALSE). AC_pr25b_*, AC_pr25bmut_*, AC_pr25bfix_* and AC_pr25_* re-ran identical (646/646 rows, verdict/generated/distinct/depth), `logs/summary-r3Greg.tsv`:
  - LQUEUE: the registration load pass is queued writes (apply_native_load_cancels, actor/mutations.rs:814-851). memory flips and the cancelled ids (:778-785) are stamped at queue time. k is queued (:795-808), then the h rewrite only if something was stamped (:834-847), on the same channel whatever k does. load_repaired is cleared on queue (:848). a crash may fall between them.
  - LUNAV: the bootstrap checkpoint read leaves native.unavailable set (:196-197, never cleared in process), so the pass is Held.
  - REGSTAMP: queued (as implemented) | all (candidate: stamp every load_repaired id at registration).
  - LATEKEEP: a late real result keeps the stamped synthetic when a prompt sits between them. push_message appends (actor/mod.rs:554-556, mutations.rs:1108-1112); dedup only scans the ToolResult run after the assistant (ST/conversation.rs:3449-3507).
  - REGSPLIT/REGREFUSE: reload and the Selected owner registration are separate steps. the pass runs only after every refusal check (actor/mod.rs:1049-1104, pass :1108). a refused registration writes nothing and keeps load_repaired. full-history writes may run before registration.
- cfgs `AC_pr25c_*` (8cbf6bf0 semantics), `AC_pr25cdd_*` (late result always dedups), `AC_pr25cfix_{loadstamp,regall}_*`, `AC_pr25cmut_cdrop_*`. receipt `logs/summary-r3G.tsv`, traces `traces-r3G.txt`. `logs/summary-r3G-dde7.tsv` is the dde7b6cc pass (atomic reload+registration), superseded.
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel r3G 'AC_pr25c*'`.

## item H: R3 prompt-between duplicate x encoder, PR #25 @8cbf6bf0

- new constants ENC (none|messages|rcg|native) and SHAPE (same|asst), vars dup/wire, invariants No400FromDup, NoSilentRealLoss, NoDupResultShipped, witness W_NoDupHist. neutral (ENC none) in every older cfg: AC_pr25c* + AC_pr25b* + AC_pr25_* re-ran identical, 1523/1523 rows, `logs/summary-r3Hreg.tsv`.
- cfgs `AC_pr25h_{same,asst}_{messages,rcg,native}` (8cbf6bf0 sel_ok env) and `AC_pr25h_fix_*` (+ load-time stamp). receipt `logs/summary-r3H.tsv`, traces `traces-r3H.txt`.
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel r3H 'AC_pr25h_*'`.

## item I: apex add33 keep-first (design), DEDUP knob

- new constants DEDUP (none|bp|a|a_bp), LEGACY (pre-fix process before the first crash), DUPREAL (true provider duplicate); actions Clean (b' in the pre-send integrity pass), RealDup; load-time b' view DV in CrashA/CrashS. invariants NoSilentRealLossKF, RealResultReachesProvider (informational, expected V under keep-first), LegacyHealed. neutral in every older cfg: AC_pr25c* + AC_pr25b* + AC_pr25_* + AC_pr25h_* re-ran identical, 1739/1739, `logs/summary-r3Ireg.tsv`.
- cfgs `AC_I_<knob>_<row>` (1920), `AC_Ix_*` (24, provider duplicate with LATE off). receipts `logs/summary-r3I.tsv`, `logs/summary-r3Ix.tsv`, traces `traces-r3I.txt`.
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel r3I 'AC_I_*' && ./run.sh AbandonedCancel r3Ix 'AC_Ix_*'`.

## item J: PR #25 @482405ff/67ec5b9f (Q1+Q2 switch+loadstamp, add30 B), merge gate

- #25 head `67ec5b9f` is test-only on `482405ff` (`git diff --stat 482405ff 67ec5b9f`: only `crates/codegen/xai-chat-state/src/actor/tests.rs` +98/-2). model is the 482405ff code; receipts labeled 482405ff/67ec5b9f.
- pre-run (model-level Q1+Q2, TLA then unchanged from I @cd2861ae): SWITCHW=true, LOADSTAMP=any, DEDUP none and a_bp, COMPGATE off. cfgs `AC_r1r2d_*` (884) + 4 RRP samples. receipt `logs/summary-r3J.tsv` (888, all Finished in). R1 and R2d closed (NoSynthReplay P). DEDUP=none: only R3 (NoRewriteAfterSend, RNS, H-row 400/Dup/Loss/Heal). DEDUP=a_bp: all safety P, only RRP. regression of older families identical 3683/3683 vs cd2861ae, `logs/summary-r3Jreg.tsv`.
- @482405ff: Q1/Q2 landed (persistence.rs:157 const true; hook stamp :688 and load stamp state.rs:233-234 still gated on the helper, which returns the const in release). add30 B: COMPGATE / ev / CompactRefuse / Retain / W_NoCompactRefuse. Selected manual `run_compact` refuses while `native_source_unretained` (compaction.rs:802-813); Inactive manual unchanged; auto already refused in every mode (:3227-3231). FullWrite unchanged. production mode is Inactive, so add30 B is latent until cutover.
- cfgs `AC_pr25j_*` (907 = r1r2d set + 23 W_NoCompactRefuse on a_bp env rows, COMPGATE true). receipt `logs/summary-r3J25.tsv` (907/907 Finished in), traces `traces-r3J.txt`. vs `AC_r1r2d_*`: 884/884 comparable invs, 0 verdict changes; all 58 rows expand (depth +0..+2). W_NoCompactRefuse V on all 23 a_bp env rows (refuse reachable; not a safety residue).
- new tests @67ec5b9f are covered: R2d "prune, bootstrap read fails" = LUNAV (AC_r1r2d/pr25j `{none,a_bp}_{sel,kfail}_lunav`, SWITCHW+LOADSTAMP any; NoSynthReplay P). n1 failed Inactive k = BR=D (inact_nw_D / inact_w_D; kfail_* is the Selected analogue; NoSynthReplay P; under none only RNS remains).
- run: `./gen-cfgs.py && ./run.sh AbandonedCancel r3J 'AC_r1r2d_*' && SKIPDONE=1 ./run.sh AbandonedCancel r3J25 'AC_pr25j_*'`.
- merge-ready for #25: yes. only R3 is left, owned by #26. add30 B does not change any safety verdict.
