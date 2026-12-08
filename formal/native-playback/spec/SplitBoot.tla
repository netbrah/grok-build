---------------------------- MODULE SplitBoot ----------------------------
(* HL review of PR #48 @631c0580 (H1): 16b58af1 reduced the plain path's guarded replace to a
   before-only check (xai-grok-shell/src/session/storage/jsonl/mod.rs:2308-2315; the removed
   refusal read authority.json's record_kind and authority.required). Bootstrap failure or
   timeout sets native unavailable and leaves memory's checkpoint None
   (xai-chat-state/src/actor/mutations.rs:449-450); native_rewrites_are_compound (:165-173) is
   then false, rewrites_settle (:161-162) is true for the shell's storage, so a prefix rewrite
   takes settle's plain branch (:253-255, :322-324) and the before-only replace rewrites the chat
   file under a compound authority memory never read. Settle does not check unavailable.
   Variant of SplitIndet.tla (unchanged). Differences, all from the code at 631c0580:
   - a reload's bootstrap may fail (bounded by MaxBF): ind and bf (memory has no checkpoint)
   - rewrites may start while Indeterminate (settle_native_rewrite has no unavailable check);
     routing is memory's: plain when no projection is pending and memory knows no compound
     lineage (ckb = "before", or bf)
   - the guarded replace checks `before` (chat file = memory at queue time, jsonl:2314) and,
     with BFIX = "a", that authority.json is not a native_compound_commit
     (native_search_history.rs:5877; ckb # "before" here)
   BFIX: "none" (631c0580) | "a" (storage refuses under a native_compound_commit authority) |
         "b" (settle holds a plain rewrite while checkpoint = None and native is unavailable) *)
EXTENDS SplitIndet

CONSTANTS BFIX, MaxBF

VARIABLES bf,   \* memory's checkpoint is None because bootstrap failed (cleared by a good reload)
          nbf,  \* bootstrap failures spent
          pu    \* ghost: a plain replace rewrote the chat file under a compound authority

bv == <<bf, nbf, pu>>
allB == <<allI, bv>>

InitB == InitI /\ bf = FALSE /\ nbf = 0 /\ pu = FALSE

\* memory's routing (mutations.rs:165-173): no pending projection, no compound checkpoint known
MemPlain == PLAINNP /\ ~pend /\ (ckb = "before" \/ bf)
Held == BFIX = "b" /\ bf /\ ind

\* SplitIndet refuses a rewrite while Indeterminate (NG); H1's path is the one exception: after a
\* failed bootstrap (bf) memory has no checkpoint and the plain guarded replace does not look at
\* the Indeterminate flag
B_RwMem ==
  /\ ~ind \/ bf
  /\ \E k \in RWKINDS:
       IF MemPlain /\ PLAINFIX = "guarded" /\ k # "integ"
       THEN ~Held /\ RewriteMemG(k) /\ UNCHANGED <<sv, ind>>
       ELSE IF MemPlain
       THEN ~Held /\ RewriteMemS(k) /\ UNCHANGED sv /\ rwg' = FALSE /\ UNCHANGED ind
       ELSE ~bf /\ RewriteMemS(k) /\ UNCHANGED sv /\ rwg' = FALSE /\ UNCHANGED ind
  /\ UNCHANGED bv

\* the guarded replace at the storage: `before` (the chat file is memory's history) and, with
\* BFIX "a", no native_compound_commit authority
BeforeOK == cbase = mbase /\ cx = nx /\ ma = 0
StorageOK == BFIX # "a" \/ ckb = "before"
B_RwOkG ==
  /\ rwg /\ rwst = "queued" /\ bg # "run"
  /\ IF BeforeOK /\ StorageOK
       THEN RewriteOkG /\ pu' = (pu \/ ckb # "before")
       ELSE /\ rwst' = "failed" /\ rwd' = FALSE
            /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, nx, cx, pushed, regfail, plost, crashAt, rwn, rev>>
            /\ UNCHANGED nv2 /\ UNCHANGED nw /\ UNCHANGED rwc /\ UNCHANGED pu
  /\ UNCHANGED <<sv, iv, bf, nbf>>
\* a late landing of the guarded replace passes the same storage checks
B_RwLate == I_RwLate /\ (~rwg \/ (BeforeOK /\ StorageOK)) /\ pu' = (pu \/ (rwg /\ ckb # "before"))
            /\ UNCHANGED <<bf, nbf>>
B_RwOkS == ~rwg /\ RewriteOkS /\ UNCHANGED <<sv, iv>> /\ UNCHANGED bv

\* a reload: memory := chat file; bootstrap succeeds (clears ind and bf) or fails
Boot == \/ ind' = FALSE /\ bf' = FALSE /\ UNCHANGED nbf
        \/ nbf < MaxBF /\ nbf' = nbf + 1 /\ ind' = TRUE /\ bf' = TRUE
B_Crash == ~LIVEREOPEN /\ CrashR2 /\ UNCHANGED <<sv, xv, rwg>> /\ Boot /\ UNCHANGED pu
B_CrashLand == ~LIVEREOPEN /\ CrashLandR2 /\ UNCHANGED <<sv, xv, rwg>> /\ Boot /\ UNCHANGED pu
\* LIVEREOPEN: one reload happens (a restart, possibly failing bootstrap); further reopens are
\* taken while Indeterminate
B_Reload == LIVEREOPEN /\ ~ind /\ nbf < MaxBF /\ crashA = 0 /\ CrashR2 /\ UNCHANGED <<sv, xv, rwg>>
            /\ nbf' = nbf + 1 /\ ind' = TRUE /\ bf' = TRUE /\ UNCHANGED pu
B_Reopen == LIVEREOPEN /\ ind /\ CrashR2 /\ UNCHANGED <<sv, xv, rwg>>
            /\ ind' = FALSE /\ bf' = FALSE /\ UNCHANGED <<nbf, pu>>

KB(A) == K(A) /\ UNCHANGED bv
NB(A) == NG(A) /\ UNCHANGED bv

NextB ==
  \/ KB(BaseR2) \/ KB(StartR2) \/ KB(Timeout1R2) \/ KB(Timeout2R2) \/ KB(BgNeverR2) \/ KB(AdoptA2)
  \/ KB(BgLandR2) \/ B_Crash \/ B_CrashLand \/ KB(PushMem2) \/ KB(AppendPrompt2) \/ KB(AppendFailR)
  \/ KB(DivergeR) \/ NB(ReconcileR2) \/ NB(StartRegR) \/ KB(RegTimeoutR) \/ KB(RecoverFaultR)
  \/ NB(ReadR) \/ KB(EndRegR)
  \/ B_RwMem \/ B_RwOkS \/ B_RwOkG \/ (I_RwFail /\ UNCHANGED bv) \/ (I_RwDropRun /\ UNCHANGED bv)
  \/ B_RwLate \/ (I_RwUnknown /\ UNCHANGED bv) \/ B_Reload \/ B_Reopen
NextFairB ==
  \/ KB(BaseR2) \/ KB(StartR2) \/ KB(Timeout1R2) \/ KB(Timeout2R2) \/ KB(BgNeverR2) \/ KB(AdoptA2)
  \/ KB(BgLandR2) \/ KB(PushMem2) \/ KB(AppendPrompt2) \/ NB(ReconcileR2) \/ NB(StartRegR)
  \/ NB(ReadR) \/ KB(EndRegR) \/ B_RwMem \/ B_RwOkS \/ B_RwOkG \/ (I_RwFail /\ UNCHANGED bv)
SpecB == InitB /\ [][NextB]_allB /\ WF_allB(NextFairB) /\ WF_allB(B_Reopen) /\ WF_allB(B_Reload)

\* no plain replace lands on the chat file while disk holds a compound authority
NoPlainOverCompound == ~pu
\* a compound authority describes the chat file once nothing is in flight and nothing is flagged
AuthChatAgree == (ckb # "before" /\ ~ind /\ rwst # "queued" /\ bg # "run") => cbase = ckb
\* after a failed bootstrap a compaction eventually commits (or the rewrite budget is spent)
RewriteAfterBoot == bf ~> (rwst = "ok" \/ ~bf \/ rwn = MaxRW)
\* the bootstrap flag clears (by a reopen)
BootClears == bf ~> ~bf
W_Bf == ~bf
W_Pu == ~pu
=============================================================================
