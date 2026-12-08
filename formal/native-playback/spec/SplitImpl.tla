---------------------------- MODULE SplitImpl ----------------------------
(* PR #48 (head 9f421bc2, split d43b3e20) against ReconcileReg's RECON = "split" (unchanged;
   this module only adds variants). Cites @9f421bc2 under crates/codegen/:
   - compound commit point: worker CAS on authority.json (xai-grok-shell/src/session/storage/
     jsonl/mod.rs:2337-2347), generation and before-boundary checks (:2349-2358), authority
     rename (:2450-2453), recovery materializes the chat file (:2459); no authority: guarded
     replace (:2308-2333)
   - actor side: settle_native_rewrite (xai-chat-state/src/actor/mutations.rs:229-300): intent
     taken (:231), dropped if memory moved (:235-240), read 5 s (:245-258), CAS against the
     authority memory knows (:261-267), prepare (:269-276), persist 5 s (:282-285), on no ack
     the landed check (:290, :303-319), memory installs only if landed (:292-299)
   - defer = drop: every failure returns after the take at :231; it runs again only when its
     trigger recurs (queue_native_rewrite :175-221; compaction :1626-1636); settled after and
     before every command (actor/mod.rs:321-323, :334-336); a second rewrite while one waits is
     not queued (:180-183)
   - compound only if a projection is pending or the checkpoint has compound lineage
     (native_rewrites_are_compound :161-169); else the plain replace (mutations.rs:123-156)
   - tail-only integrity repair appends (:194-208)
   - reconcile rebase + re-append (actor/mod.rs:1418-1455); c32 re-derive (:1457-1480)
   Variants:
   DROP "norecur": the dropped rewrite never re-runs (= ReconcileReg as committed);
        "recur": it re-runs at a later trigger (bounded by MaxRW)
   PLAINNP TRUE: rewrites with no pending projection and no compound lineage (ckb = "before")
        take the plain path (memory first, fire-and-forget replace), integrity repair included
   LATE TRUE: the compound's ack and the landed check both time out (5 s + 5 s on the serial
        worker) but the compound lands afterwards; the actor treats it as not landed (:290-294)
   DROPRUN TRUE: a rewrite settled while the projection write is in flight is dropped (its read
        queues behind the write and times out, :245-258) instead of waiting *)
EXTENDS ReconcileReg

CONSTANTS DROP, PLAINNP, LATE, DROPRUN

VARIABLES rwd,  \* the last rewrite was a compound that was dropped (memory unchanged by it)
          rwc   \* the queued rewrite is a compound

xv == <<rwd, rwc>>
allX == <<allS, xv>>

PB == PLAINNP /\ ~pend /\ ckb = "before"
PlainS(k) == Plain(k) \/ PB
InitS == InitR2 /\ rwd = FALSE /\ rwc = FALSE
RwEnabled == rwst = "none" \/ (DROP = "recur" /\ rwd /\ rwst = "failed")

RewriteMemS(k) ==
  /\ ON /\ rwn < MaxRW /\ RwEnabled /\ pc = "failed" /\ ap = "idle" /\ ActorFree /\ nx <= cx + ma
  /\ rwn' = rwn + 1 /\ rwk' = k /\ rwd' = FALSE
  /\ IF k = "integ" /\ SPLITLIKE /\ ~PB
       THEN /\ rwst' = "ok" /\ rwc' = FALSE
            /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, rwb, rwx, ma>>
       ELSE /\ rwst' = "queued"
            /\ IF k = "integ"
                 THEN rwb' = mbase /\ rwx' = nx /\ rwc' = FALSE /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, ma>>
               ELSE IF AtomicRw /\ ~PlainS(k)
                 THEN rwb' = "cmp" /\ rwx' = 0 /\ rwc' = TRUE /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, ma>>
               ELSE /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0 /\ ma' = 0 /\ rwb' = "cmp" /\ rwx' = 0
                    /\ rwc' = FALSE
                    /\ IF RECON = "m_split_ckfirst" THEN ckb' = "cmp" /\ mck' = "cmp" ELSE UNCHANGED <<ckb, mck>>
  /\ UNCHANGED allv /\ UNCHANGED <<cbase, cx, regfail, plost, crashAt, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, lref>> /\ UNCHANGED <<fl, cdv>>

RewriteOkS ==
  /\ rwst = "queued" /\ bg # "run"
  /\ IF rwc
       THEN IF ckb = mck \/ RECON = "m_split_nocas"
              THEN /\ rwst' = "ok" /\ ckb' = "cmp" /\ mck' = "cmp" /\ cbase' = "cmp" /\ cx' = 0
                   /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0 /\ ma' = 0 /\ Overwrite /\ rwd' = FALSE
              ELSE /\ rwst' = "failed" /\ rwd' = TRUE
                   /\ UNCHANGED <<ckb, mck, cbase, cx, mbase, nx, pushed, ma, cdv>>
       ELSE /\ rwst' = "ok" /\ cbase' = rwb /\ cx' = rwx /\ ma' = 0 /\ Overwrite /\ rwd' = FALSE
            /\ UNCHANGED <<ckb, mck, mbase, nx, pushed>>
  /\ UNCHANGED allv /\ UNCHANGED <<regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, rwk, lref>> /\ UNCHANGED <<rwb, rwx, fl>> /\ UNCHANGED rwc

RewriteFailS == RewriteFailR2 /\ rwd' = rwc /\ UNCHANGED rwc

\* the code drops a rewrite settled while the projection write runs (read times out)
RewriteDropRunS ==
  /\ DROPRUN /\ rwst = "queued" /\ rwc /\ bg = "run"
  /\ rwst' = "failed" /\ rwd' = TRUE
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, nx, cx, pushed, regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED nv2 /\ UNCHANGED nw /\ UNCHANGED rwc

\* unacknowledged, landed check timed out, lands afterwards: disk rewritten, memory not
RewriteLateS ==
  /\ LATE /\ rwst = "queued" /\ rwc /\ bg # "run" /\ ckb = mck
  /\ rwst' = "failed" /\ rwd' = TRUE
  /\ ckb' = "cmp" /\ cbase' = "cmp" /\ cx' = 0 /\ Overwrite
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, nx, pushed, regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED <<mck, rph, regok, tr, rf, rwk, lref>> /\ UNCHANGED <<rwb, rwx, fl, ma>> /\ UNCHANGED rwc

S_Base == BaseR2 /\ UNCHANGED <<sv, xv>>
S_Start == StartR2 /\ UNCHANGED <<sv, xv>>
S_Timeout1 == Timeout1R2 /\ UNCHANGED <<sv, xv>>
S_Timeout2 == Timeout2R2 /\ UNCHANGED <<sv, xv>>
S_BgNever == BgNeverR2 /\ UNCHANGED <<sv, xv>>
S_AdoptA2 == AdoptA2 /\ UNCHANGED <<sv, xv>>
S_BgLand == BgLandR2 /\ UNCHANGED <<sv, xv>>
S_Crash == CrashR2 /\ UNCHANGED <<sv, xv>>
S_CrashLand == CrashLandR2 /\ UNCHANGED <<sv, xv>>
S_PushMem2 == PushMem2 /\ UNCHANGED <<sv, xv>>
S_AppendPrompt2 == AppendPrompt2 /\ UNCHANGED <<sv, xv>>
S_AppendFailR == AppendFailR /\ UNCHANGED <<sv, xv>>
S_DivergeR == DivergeR /\ UNCHANGED <<sv, xv>>
S_Reconcile == ReconcileR2 /\ UNCHANGED <<sv, xv>>
S_StartRegR == StartRegR /\ UNCHANGED <<sv, xv>>
S_RegTimeoutR == RegTimeoutR /\ UNCHANGED <<sv, xv>>
S_RecoverFaultR == RecoverFaultR /\ UNCHANGED <<sv, xv>>
S_ReadR == ReadR /\ UNCHANGED <<sv, xv>>
S_EndRegR == EndRegR /\ UNCHANGED <<sv, xv>>
S_RwMem == \E k \in RWKINDS : RewriteMemS(k) /\ UNCHANGED sv
S_RwOk == RewriteOkS /\ UNCHANGED sv
S_RwFail == RewriteFailS /\ UNCHANGED sv
S_RwDropRun == RewriteDropRunS /\ UNCHANGED sv
S_RwLate == RewriteLateS /\ UNCHANGED sv
NextS == S_Base \/ S_Start \/ S_Timeout1 \/ S_Timeout2 \/ S_BgNever \/ S_AdoptA2 \/ S_BgLand \/ S_Crash \/ S_CrashLand \/ S_PushMem2 \/ S_AppendPrompt2 \/ S_AppendFailR \/ S_DivergeR \/ S_Reconcile \/ S_StartRegR \/ S_RegTimeoutR \/ S_RecoverFaultR \/ S_ReadR \/ S_EndRegR \/ S_RwMem \/ S_RwOk \/ S_RwFail \/ S_RwDropRun \/ S_RwLate
NextFairS == S_Base \/ S_Start \/ S_Timeout1 \/ S_Timeout2 \/ S_BgNever \/ S_AdoptA2 \/ S_BgLand \/ S_PushMem2 \/ S_AppendPrompt2 \/ S_Reconcile \/ S_StartRegR \/ S_ReadR \/ S_EndRegR \/ S_RwMem \/ S_RwOk \/ S_RwFail
SpecS == InitS /\ [][NextS]_allX /\ WF_allX(NextFairS)

\* a dropped compound leaves memory, the chat file and memory's view of the authority as they were
DropAgree == (rwd /\ rwst = "failed") => (mck = ckb /\ ((~pend /\ bg # "run") => mbase = cbase))
\* MemChatAgree in every state but an in-flight replace (no exclusion for failed rewrites)
MemChatAgreeF == rwst # "queued" => MemChatAgree
W_Dropped == ~rwd
W_Recur == ~(rwd = FALSE /\ rwn = 2 /\ rwst = "ok")
=============================================================================
