---------------------------- MODULE SplitIndet ----------------------------
(* HL's rulings on PR #48 (head 9f421bc2) as variants of SplitImpl.tla (unchanged):
   LATEFIX "indet": an unknown landed answer (native_rewrite_landed times out,
     xai-chat-state/src/actor/mutations.rs:290, :303-319) sets the session's sticky native
     Indeterminate instead of dropping the rewrite as not landed; the 5 s limit stays. The
     compound may still land afterwards (RwLate) or never (RwUnknown).
     While Indeterminate: no registration (reconcile, read) and no rewrite starts; prompts
     are still pushed and appended. Only a reload clears it: a process restart or a reopen
     builds a new actor from disk (memory := chat file, checkpoint := disk).
   PLAINFIX "guarded": a rewrite with no pending projection and no compound lineage goes
     through settle_native_rewrite with the no-authority guarded replace (storage
     jsonl/mod.rs:2308-2333): persist first, install in memory only on the ack; failure
     changes nothing; an unknown landed answer is handled as above.
   LIVEREOPEN TRUE: a reopen is eventually taken while Indeterminate (weak fairness); it is
     then the only reload (no crash), so MaxCrashA = 1 is the reopen's budget. *)
EXTENDS SplitImpl

CONSTANTS LATEFIX, PLAINFIX, LIVEREOPEN

VARIABLES ind,  \* sticky native Indeterminate (actor memory)
          rwg   \* the queued rewrite is a guarded plain replace

iv == <<ind, rwg>>
allI == <<allX, iv>>

PBG == PB /\ PLAINFIX = "guarded"
InitI == InitS /\ ind = FALSE /\ rwg = FALSE

RewriteMemG(k) ==
  /\ ON /\ rwn < MaxRW /\ RwEnabled /\ pc = "failed" /\ ap = "idle" /\ ActorFree /\ nx <= cx + ma
  /\ rwn' = rwn + 1 /\ rwk' = k /\ rwd' = FALSE
  /\ rwst' = "queued" /\ rwb' = "cmp" /\ rwx' = 0 /\ rwc' = FALSE /\ rwg' = TRUE
  /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, ma>>
  /\ UNCHANGED allv /\ UNCHANGED <<cbase, cx, regfail, plost, crashAt, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, lref>> /\ UNCHANGED <<fl, cdv>>

I_RwMem ==
  /\ ~ind
  /\ \E k \in RWKINDS:
       IF PBG /\ k # "integ"
       THEN RewriteMemG(k) /\ UNCHANGED <<sv, ind>>
       ELSE RewriteMemS(k) /\ UNCHANGED sv /\ rwg' = FALSE /\ UNCHANGED ind

\* guarded replace acked: disk first, then memory
RewriteOkG ==
  /\ rwg /\ rwst = "queued" /\ bg # "run"
  /\ rwst' = "ok" /\ cbase' = "cmp" /\ cx' = 0 /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0
  /\ ma' = 0 /\ Overwrite /\ rwd' = FALSE
  /\ UNCHANGED <<ckb, mck>>
  /\ UNCHANGED allv /\ UNCHANGED <<regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, rwk, lref>> /\ UNCHANGED <<rwb, rwx, fl>> /\ UNCHANGED rwc

I_RwOk == \/ (~rwg /\ RewriteOkS /\ UNCHANGED <<sv, iv>>)
          \/ (RewriteOkG /\ UNCHANGED <<sv, iv>>)
\* failure (warned, nothing changed on disk or in memory)
I_RwFail == RewriteFailS /\ UNCHANGED <<sv, iv>>
I_RwDropRun == RewriteDropRunS /\ UNCHANGED <<sv, iv>>

\* the ack and the landed check time out; the write lands afterwards
RewriteLateG ==
  /\ LATE /\ rwg /\ rwst = "queued" /\ bg # "run"
  /\ rwst' = "failed" /\ rwd' = TRUE
  /\ cbase' = "cmp" /\ cx' = 0 /\ Overwrite
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, nx, pushed, regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED <<ckb, mck, rph, regok, tr, rf, rwk, lref>> /\ UNCHANGED <<rwb, rwx, fl, ma>> /\ UNCHANGED rwc
I_RwLate ==
  /\ \/ (~rwg /\ RewriteLateS) \/ RewriteLateG
  /\ ind' = (LATEFIX = "indet") /\ UNCHANGED <<sv, rwg>>
\* the ack and the landed check time out; the write never lands (indet only: otherwise it is RwFail)
I_RwUnknown ==
  /\ LATE /\ LATEFIX = "indet" /\ (rwc \/ rwg) /\ RewriteFailS
  /\ ind' = TRUE /\ UNCHANGED <<sv, rwg>>

\* a reload clears Indeterminate: restart or reopen rebuilds memory from disk
I_Crash == ~LIVEREOPEN /\ CrashR2 /\ ind' = FALSE /\ UNCHANGED <<sv, xv, rwg>>
I_CrashLand == ~LIVEREOPEN /\ CrashLandR2 /\ ind' = FALSE /\ UNCHANGED <<sv, xv, rwg>>
I_Reopen == LIVEREOPEN /\ ind /\ CrashR2 /\ ind' = FALSE /\ UNCHANGED <<sv, xv, rwg>>

K(A) == A /\ UNCHANGED <<sv, xv, iv>>
\* registration is refused while Indeterminate (fail closed)
NG(A) == ~ind /\ K(A)

NextI ==
  \/ K(BaseR2) \/ K(StartR2) \/ K(Timeout1R2) \/ K(Timeout2R2) \/ K(BgNeverR2) \/ K(AdoptA2)
  \/ K(BgLandR2) \/ I_Crash \/ I_CrashLand \/ K(PushMem2) \/ K(AppendPrompt2) \/ K(AppendFailR)
  \/ K(DivergeR) \/ NG(ReconcileR2) \/ NG(StartRegR) \/ K(RegTimeoutR) \/ K(RecoverFaultR)
  \/ NG(ReadR) \/ K(EndRegR)
  \/ I_RwMem \/ I_RwOk \/ I_RwFail \/ I_RwDropRun \/ I_RwLate \/ I_RwUnknown \/ I_Reopen
NextFairI ==
  \/ K(BaseR2) \/ K(StartR2) \/ K(Timeout1R2) \/ K(Timeout2R2) \/ K(BgNeverR2) \/ K(AdoptA2)
  \/ K(BgLandR2) \/ K(PushMem2) \/ K(AppendPrompt2) \/ NG(ReconcileR2) \/ NG(StartRegR)
  \/ NG(ReadR) \/ K(EndRegR) \/ I_RwMem \/ I_RwOk \/ I_RwFail \/ I_Reopen
SpecI == InitI /\ [][NextI]_allI /\ WF_allI(NextFairI) /\ WF_allI(I_Reopen)

\* every disk/memory divergence is flagged
NoHiddenRewriteI == NoHiddenRewrite \/ ind
MemChatAgreeFI == MemChatAgreeF \/ ind
\* fail closed: while Indeterminate no registration is held or running
FailClosedI == ind => (~regok /\ rph = "idle")
\* after a reload memory agrees with disk (checked at every state with no flag and no rewrite in flight)
ReloadAgreeI == [][(ind /\ ~ind') => (mbase' = cbase' /\ mck' = ckb')]_allI
IndClears == ind ~> ~ind
W_Indet == ~ind
=============================================================================
