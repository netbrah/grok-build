---------------------------- MODULE BudgetJoint ----------------------------
(* kp-bud, PR #49 head cbbccb60 (stacked on 16b58af1 = #48 631c0580 minus two test-only commits;
   the code at 16b58af1 and 631c0580 is identical). Joint check of BudgetSample (iii), the
   ReconcileReg split and SplitIndet's 631c0580 behaviour (drop on defer, Indeterminate on an
   unknown landed answer, guarded plain replace). SplitIndet and everything under it are
   unchanged; this module adds a turn controller, a token size and the settle-time reconcile.
   Cites @cbbccb60 under crates/codegen/ (turn.rs = xai-grok-shell/src/session/acp_session_impl/
   turn.rs, compaction.rs = xai-grok-shell/src/session/compaction.rs, mutations.rs and mod.rs =
   xai-chat-state/src/actor/):
   - sampling loop turn.rs:2981; pre-sampling auto-compaction :3113-3123 (compaction_ran);
     top gate :3129-3135 budget_gate_before_sample(!compaction_ran && ...) (may compact once);
     Selected registration :3258-3275 (refused -> native_history_owner_refused, turn fails);
     refuse-only gate after registration :3301-3303; request built :3305; the tool-loop
     preflight compacts and `continue`s to :2981 (:4638-4648), every other re-sample too
   - gate compaction.rs:1616-1642: over = estimated > window (:1645-1654); !may_compact or
     suppressed -> refuse; else run_compact_only once, refuse if still over; refusal
     context_budget_exceeded (:1657-1671)
   - reconcile before every compaction compaction.rs:1594-1610 (5 s; error or timeout only
     warns), called at the top of the compaction (:1780)
   - acked install compaction.rs:1504-1509, :2984-2989 -> handle.rs:495 ->
     ReplaceConversationForCompactionAcked (mod.rs:738): replace_conversation(items, true)
     queues the intent when rewrites_settle() (mutations.rs:1683-1699; true for the shell's
     storage, session/chat_persistence.rs:84-86), then settle_native_rewrite's bool;
     false -> compaction_not_committed (compaction.rs:1676-1680)
   - settle_native_rewrite mutations.rs:234-...: dropped if memory moved (:243-249); compound:
     read 5 s, unreadable -> deferred = dropped (:256-270); disk authority not the one memory
     knows and a projection pending -> reconcile in the settle, retry the compaction on the
     reconciled history once (:274-298), otherwise dropped (:299-310); plain: guarded replace
     (:253-254, :322-324); unknown landed answer -> Indeterminate (:351)
   Constants: DESIGN "cbb" (cbbccb60) | "iii" (cbb + a reconcile at the start of every turn,
     BudgetSample's PreRec) | mutants "Ma" (no reconcile before the compaction), "Mb" (the ack
     is not awaited: the gate reads memory while the install is queued), "Mc" (no gate), "Md"
     (the gate never refuses), "Me" (no gate after registration), "prod" (631c0580: no gate,
     no pre-reconcile, ack not awaited)
   SETTLEREC: the settle-time reconcile and retry (mutations.rs:274-298) is modelled
   WEDGE "as_is" (631c0580: the guarded plain replace leaves the non-compound checkpoint, the
   wedge of item 2) | "fix" (the acked plain rewrite also moves the disk checkpoint past the
   rewritten prefix, as option A_pre or B_anchor of WedgeFix.tla does for registration)
   SZB, SZA: token size of the before and after images (the compacted image is 0); every
   memory item after the base is 1; W window; THR auto-compaction threshold *)
EXTENDS SplitIndet

CONSTANTS DESIGN, SETTLEREC, SZB, SZA, W, THR, MaxTurn, MaxSlow, WEDGE

VARIABLES tq,    \* turn phase
          cr,    \* compaction_ran this turn (turn.rs:3113)
          tn,    \* turns started
          tsel,  \* this turn is Selected (registers a native owner)
          sl,    \* slow-disk skips of a reconcile spent
          ovs,   \* a sample went out over the window
          oks,   \* a sample went out inside the window
          nref,  \* budget refusals (context_budget_exceeded)
          rref,  \* registration refusals (native_history_owner_refused)
          s0,    \* the turn began with nothing in flight (projection none or landed) and not Indeterminate
          ef,    \* an environment fault or a model bound hit in this turn
          nl,    \* a budget refusal in an s0 turn with no fault
          rt     \* a registration step ran this turn

jv == <<tq, cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
allJ == <<allI, jv>>

JSize(b) == CASE b = "before" -> SZB [] b = "after" -> SZA [] OTHER -> 0
JTok == JSize(mbase) + nx
JOver == JTok > W

JPRE == DESIGN = "iii"
JREC == DESIGN \notin {"Ma", "prod"}
JWAITACK == DESIGN \notin {"Mb", "prod"}
JGATE == DESIGN \notin {"Mc", "prod"}
JREFUSE == DESIGN # "Md"
JGATE2 == DESIGN \notin {"Me", "Mc", "prod"}

InitJ == InitI /\ tq = "idle" /\ cr = FALSE /\ tn = 0 /\ tsel = FALSE /\ sl = 0 /\ ovs = FALSE
         /\ oks = FALSE /\ nref = 0 /\ rref = 0 /\ s0 = FALSE /\ ef = FALSE /\ nl = FALSE /\ rt = FALSE

\* SplitIndet steps that are not part of the turn (the turn controller is unchanged)
JF(A) == A /\ UNCHANGED jv
\* an environment fault: marks the turn
JE(A) == A /\ ef' = TRUE /\ UNCHANGED <<tq, cr, tn, tsel, sl, ovs, oks, nref, rref, s0, nl, rt>>
\* a crash or reopen ends the turn
JX(A) == A /\ tq' = "idle" /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>

JIdle == pc = "failed" /\ ap = "idle"

J_Start ==
  /\ tq = "idle" /\ JIdle /\ ~regok /\ tn < MaxTurn /\ rwst # "queued" /\ rph = "idle"
  /\ tn' = tn + 1 /\ cr' = FALSE /\ ef' = FALSE /\ rt' = FALSE
  /\ s0' = ((~pend \/ bg = "landed") /\ ~ind)
  /\ \E s \in BOOLEAN : tsel' = s
  /\ tq' = IF JPRE THEN "prerec" ELSE "auto"
  /\ UNCHANGED <<sl, ovs, oks, nref, rref, nl>> /\ UNCHANGED allI

\* a bounded reconcile of a pending projection; nothing to do, in flight (timeout), or
\* Indeterminate (refused) -> continue; slow disk -> continue (fault)
JRecOK == ~ind /\ ReconcileR2 /\ UNCHANGED <<sv, xv, iv>>
JRecWait == pend /\ bg \in {"landed", "never"} /\ ~ind /\ (rwst = "queued" \/ nx > cx + ma)
J_RecTo(from, to) ==
  /\ tq = from
  /\ \/ JRecOK /\ tq' = "rx" \o to /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
     \/ /\ (~pend \/ bg \notin {"landed", "never"} \/ ind) /\ tq' = to /\ UNCHANGED allI
        /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
     \/ /\ ~(~pend \/ bg \notin {"landed", "never"} \/ ind) /\ ~JRecWait /\ ~ENABLED JRecOK
        /\ tq' = to /\ ef' = TRUE /\ UNCHANGED allI
        /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, nl, rt>>
     \/ /\ sl < MaxSlow /\ sl' = sl + 1 /\ ef' = TRUE /\ tq' = to /\ UNCHANGED allI
        /\ UNCHANGED <<cr, tn, tsel, ovs, oks, nref, rref, s0, nl, rt>>
\* the reconcile is not a registration: its "read" phase is not entered
J_RecX ==
  /\ tq \in {"rxauto", "rxrw"} /\ tq' = (IF tq = "rxauto" THEN "auto" ELSE "rw") /\ rph' = "idle"
  /\ UNCHANGED allR /\ UNCHANGED <<ckb, mck, regok, tr, rf, rwk, lref>> /\ UNCHANGED nw
  /\ UNCHANGED <<sv, xv, iv>> /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
J_PreRec == J_RecTo("prerec", "auto")
J_Rec == J_RecTo("rec", "rw")

\* turn.rs:3113-3123
J_Auto ==
  /\ tq = "auto"
  /\ IF JTok >= THR THEN cr' = TRUE /\ tq' = (IF JREC THEN "rec" ELSE "rw")
     ELSE tq' = "gate1" /\ UNCHANGED cr
  /\ UNCHANGED <<tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>> /\ UNCHANGED allI

\* the compaction's acked install: replace_conversation queues the intent (compound, or the
\* guarded plain replace; memory first only for a storage without acked rewrites)
JRwFree == rwst # "queued" /\ JIdle /\ ActorFree /\ nx <= cx + ma
J_RwStart ==
  /\ tq = "rw" /\ ~ind /\ rwn < MaxRW /\ JRwFree
  /\ rwn' = rwn + 1 /\ rwk' = "compact" /\ rwd' = FALSE /\ rwst' = "queued"
  /\ IF PBG THEN rwb' = "cmp" /\ rwx' = 0 /\ rwc' = FALSE /\ rwg' = TRUE
                 /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, ma>>
     ELSE IF ~PB THEN rwb' = "cmp" /\ rwx' = 0 /\ rwc' = TRUE /\ rwg' = FALSE
                      /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, ma>>
     ELSE /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0 /\ ma' = 0 /\ rwb' = "cmp" /\ rwx' = 0
          /\ rwc' = FALSE /\ rwg' = FALSE /\ UNCHANGED <<ckb, mck>>
  /\ UNCHANGED allv /\ UNCHANGED <<cbase, cx, regfail, plost, crashAt, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, lref>> /\ UNCHANGED <<fl, cdv>> /\ UNCHANGED <<sv, ind>>
  /\ tq' = IF JWAITACK THEN "wait" ELSE "gate1"
  /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
\* the compaction cannot start: Indeterminate (the CAS or the guard refuses it in the code) or
\* the model's rewrite bound (fault)
J_RwNo ==
  /\ tq = "rw" /\ JRwFree /\ (ind \/ rwn = MaxRW)
  /\ tq' = "gate1" /\ ef' = (ef \/ ~ind)
  /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, nl, rt>> /\ UNCHANGED allI
J_Wait ==
  /\ tq = "wait" /\ rwst # "queued" /\ tq' = "gate1"
  /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>> /\ UNCHANGED allI

JRefuse == tq' = "idle" /\ nref' = nref + 1 /\ nl' = (nl \/ (s0 /\ ~ef))
          /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, rref, s0, ef, rt>>

\* turn.rs:3129-3135 / compaction.rs:1616-1642
J_Gate1 ==
  /\ tq = "gate1"
  /\ IF ~JGATE \/ ~JOver THEN tq' = "reg" /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
     ELSE IF ~cr THEN cr' = TRUE /\ tq' = (IF JREC THEN "rec" ELSE "rw")
                      /\ UNCHANGED <<tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
     ELSE IF JREFUSE THEN JRefuse
     ELSE tq' = "reg" /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
  /\ UNCHANGED allI

\* Selected registration (turn.rs:3258-3275 -> mod.rs:1238-...), only inside the turn
JRegA == \/ NG(ReconcileR2) \/ NG(StartRegR) \/ NG(ReadR)
JRegE == \/ K(RegTimeoutR) \/ K(RecoverFaultR)
J_Reg ==
  /\ tq = "reg" /\ tsel
  /\ \/ JRegA /\ rt' = TRUE /\ UNCHANGED <<tq, cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl>>
     \/ JRegE /\ rt' = TRUE /\ ef' = TRUE /\ UNCHANGED <<tq, cr, tn, tsel, sl, ovs, oks, nref, rref, s0, nl>>
JRegBlocked == rwst # "queued" /\ nx <= cx + ma /\ bg # "run" /\ ~ENABLED JRegA
J_RegEnd ==
  /\ tq = "reg"
  /\ IF ~tsel \/ regok THEN tq' = "gate2" /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
                            /\ UNCHANGED allI
     ELSE /\ ((rph = "idle" /\ (rt \/ JRegBlocked)) \/ (rph = "read" /\ JRegBlocked))
          /\ tq' = "idle" /\ rref' = rref + 1 /\ rph' = "idle"
          /\ ef' = (ef \/ rph = "read")
          /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, s0, nl, rt>>
          /\ UNCHANGED allR /\ UNCHANGED <<ckb, mck, regok, tr, rf, rwk, lref>> /\ UNCHANGED nw
          /\ UNCHANGED <<sv, xv, iv>>

\* the turn ends: the owner guard is dropped (the next Selected turn registers again)
JRelease == regok' = FALSE /\ UNCHANGED allR /\ UNCHANGED <<ckb, mck, rph, tr, rf, rwk, lref>>
            /\ UNCHANGED nw /\ UNCHANGED <<sv, xv, iv>>
\* turn.rs:3301-3303 refuse-only
J_Gate2 ==
  /\ tq = "gate2"
  /\ IF JGATE2 /\ JOver /\ JREFUSE THEN JRefuse /\ JRelease
     ELSE tq' = "sample" /\ UNCHANGED <<cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl, rt>>
          /\ UNCHANGED allI

J_Sample ==
  /\ tq = "sample"
  /\ IF JOver THEN ovs' = TRUE /\ UNCHANGED oks ELSE oks' = TRUE /\ UNCHANGED ovs
  /\ tq' = "idle"
  /\ UNCHANGED <<cr, tn, tsel, sl, nref, rref, s0, ef, nl, rt>> /\ JRelease

\* the settle-time reconcile (mutations.rs:274-298): a compound compaction whose CAS sees the
\* landed projection reconciles it (rebase + re-append, AdoptRA) and retries on the reconciled
\* history; the retry commits
JRecAdopts == bg = "landed" /\ mbase # "cmp" /\ cdv # "yes"
             /\ (~Moved \/ (cbase = "after" /\ cx + ma = nx))
JSettleRecCase == SETTLEREC /\ rwst = "queued" /\ rwc /\ rwk = "compact" /\ bg # "run" /\ ckb # mck
                 /\ pend /\ ~fl /\ nx <= cx + ma
J_RwRec ==
  /\ JSettleRecCase /\ JRecAdopts
  /\ mg' = dg /\ dg' = dg /\ ackg' = dg /\ md' = TRUE /\ pend' = FALSE /\ bg' = "idle"
  /\ UNCHANGED <<pc, hist, disc, prep, landed, lands, divs, iters, retries, quiet, last>>
  /\ UNCHANGED <<refs, dretries, nats, ap, code, crashA>>
  /\ rwst' = "ok" /\ ckb' = "cmp" /\ mck' = "cmp" /\ cbase' = "cmp" /\ cx' = 0
  /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0 /\ ma' = 0 /\ Overwrite /\ rwd' = FALSE
  /\ UNCHANGED <<regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, rwk, lref>> /\ UNCHANGED <<rwb, rwx, fl>> /\ UNCHANGED rwc
  /\ UNCHANGED <<sv, iv>> /\ UNCHANGED jv
\* WEDGE "fix": the guarded replace's ack also leaves a checkpoint that matches the rewritten history
RewriteOkGFix ==
  /\ rwg /\ rwst = "queued" /\ bg # "run"
  /\ rwst' = "ok" /\ cbase' = "cmp" /\ cx' = 0 /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0
  /\ ma' = 0 /\ Overwrite /\ rwd' = FALSE /\ ckb' = "cmp" /\ mck' = "cmp"
  /\ UNCHANGED allv /\ UNCHANGED <<regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, rwk, lref>> /\ UNCHANGED <<rwb, rwx, fl>> /\ UNCHANGED rwc
  /\ UNCHANGED <<sv, iv>> /\ UNCHANGED jv
\* with SETTLEREC the CAS-stale drop of RewriteOkS is replaced by J_RwRec where that applies
J_RwOk == \/ ~(JSettleRecCase /\ JRecAdopts) /\ ~(WEDGE = "fix" /\ rwg) /\ JF(I_RwOk)
          \/ WEDGE = "fix" /\ RewriteOkGFix

\* compaction is a turn step only; other kinds stay free
J_RwOther ==
  /\ ~ind
  /\ \E k \in RWKINDS \ {"compact"}:
       IF PBG /\ k # "integ"
       THEN RewriteMemG(k) /\ UNCHANGED <<sv, ind>>
       ELSE RewriteMemS(k) /\ UNCHANGED sv /\ rwg' = FALSE /\ UNCHANGED ind
  /\ UNCHANGED jv

NextJ ==
  \/ JF(K(BaseR2)) \/ JF(K(StartR2)) \/ JF(K(Timeout1R2)) \/ JF(K(Timeout2R2)) \/ JF(K(BgNeverR2))
  \/ JF(K(AdoptA2)) \/ JF(K(BgLandR2)) \/ JX(I_Crash) \/ JX(I_CrashLand) \/ JX(I_Reopen)
  \/ (tq = "idle" /\ JF(K(PushMem2))) \/ JF(K(AppendPrompt2)) \/ JE(K(AppendFailR)) \/ JE(K(DivergeR))
  \/ J_RwOther \/ J_RwOk \/ JE(I_RwFail) \/ JE(I_RwDropRun) \/ JE(I_RwLate) \/ JE(I_RwUnknown) \/ J_RwRec
  \/ J_Start \/ J_PreRec \/ J_Auto \/ J_Rec \/ J_RecX \/ J_RwStart \/ J_RwNo \/ J_Wait \/ J_Gate1
  \/ J_Reg \/ J_RegEnd \/ J_Gate2 \/ J_Sample
NextFairJ ==
  \/ JF(K(BaseR2)) \/ JF(K(StartR2)) \/ JF(K(Timeout1R2)) \/ JF(K(Timeout2R2)) \/ JF(K(BgNeverR2))
  \/ JF(K(AdoptA2)) \/ JF(K(BgLandR2)) \/ JF(K(AppendPrompt2))
  \/ J_RwOk \/ J_RwRec \/ J_Start \/ J_PreRec \/ J_Auto \/ J_Rec \/ J_RecX \/ J_RwStart \/ J_RwNo \/ J_Wait
  \/ J_Gate1 \/ (tq = "reg" /\ tsel /\ JRegA /\ rt' = TRUE
                 /\ UNCHANGED <<tq, cr, tn, tsel, sl, ovs, oks, nref, rref, s0, ef, nl>>)
  \/ J_RegEnd \/ J_Gate2 \/ J_Sample
SpecJ == InitJ /\ [][NextJ]_allJ /\ WF_allJ(NextFairJ) /\ WF_allJ(JX(I_Reopen))

NoOverBudgetSample == ~ovs
NoNeedlessRefuse == ~nl
\* a turn of the refused session eventually samples inside the window (or the turn budget is
\* spent); pc = "done": the first turn was not refused, outside this model's session
SamplesEventually == <>(oks \/ tn = MaxTurn \/ pc = "done")
\* with no faults a turn samples
SamplesEventuallyStrict == <>(oks \/ pc = "done")
W_Refused == nref = 0
W_Sampled == ~oks
W_RegRefused == rref = 0
=============================================================================
