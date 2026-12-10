---------------------------- MODULE BlobReopenImpl ----------------------------
(* Conformance of grok-build#46 c4f9f88a with BlobReopen's DESIGN "open",     *)
(* DIRONCE, OPENFAIL "fallback". BlobReopen.tla is unchanged.                 *)
(* Two code behaviours the base model does not have:                          *)
(*  - s3_reestablish stops at the 30 s budget between files and then still     *)
(*    runs s3_sync_parents on the files it already synced, flagging only      *)
(*    those (jsonl:3912-3921): a partial OpenDir, then the gate ends.          *)
(*    Base OpenDir needs otodo = {} and OpenTimeout drops opend.              *)
(*  - the flagged stamp is the synced fd's metadata at file-sync time         *)
(*    (jsonl:3812-3818), not the path's stamp at dir-sync time.               *)
(* PARTIAL: enable the partial OpenDir. STAMPAT: "sync" (code) | "dir" (base). *)
EXTENDS BlobReopen
CONSTANTS PARTIAL, STAMPAT
VARIABLE ost
varsI == <<vars, ost>>

InitI == Init /\ ost = [b \in B |-> NONE]

OpenStepI(b) == OpenStep(b) /\ ost' = [ost EXCEPT ![b] = st[b]]
Rec(b) == IF STAMPAT = "sync" THEN ost[b] ELSE st[b]

OpenDirI ==
  /\ SYNCOPEN /\ DIRONCE /\ otodo = {} /\ opend # {}
  /\ IF DESIGN = "open" THEN ph = "opening" ELSE ph \in {"ready", "commit", "renamed"}
  /\ se' = DirAll /\ ent' = [b \in B |-> IF b \in opend /\ Reuse THEN Rec(b) ELSE ent[b]]
  /\ opend' = {} /\ osync' = osync + 1
  /\ UNCHANGED <<vis, sd, st, av, sa, ph, inproc, ostate, otodo, cmv, ost>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, exts, reopens, fails, opens, aac>>

\* budget hit with files left: sync the parents of the files already synced, flag only
\* those, and let the open continue; the first commit syncs the rest (fallback)
OpenPartial ==
  /\ PARTIAL /\ SYNCOPEN /\ DIRONCE /\ DESIGN = "open" /\ ph = "opening"
  /\ otodo # {} /\ opend # {} /\ fails < MaxFail /\ fails' = fails + 1
  /\ se' = DirAll /\ ent' = [b \in B |-> IF b \in opend /\ Reuse THEN Rec(b) ELSE ent[b]]
  /\ osync' = osync + 1 /\ opend' = {} /\ otodo' = {} /\ ostate' = "failed" /\ ph' = "ready"
  /\ UNCHANGED <<vis, sd, st, av, sa, inproc, cmv, ost>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, exts, reopens, opens, aac>>

NextI ==
  \/ (Begin \/ DirOnce \/ Rename \/ Ack \/ Open \/ OpenDone \/ OpenTimeout
      \/ Close \/ ProcCrash \/ PowerLoss) /\ UNCHANGED ost
  \/ OpenDirI \/ OpenPartial
  \/ \E b \in B: \/ (Refuse(b) \/ Skip(b) \/ SyncEx(b) \/ WriteNew(b) \/ Fail(b)
                     \/ ExtRewrite(b) \/ ExtCopy(b)) /\ UNCHANGED ost
                 \/ OpenStepI(b)

SpecI == InitI /\ [][NextI]_varsI
\* witness (expected VIOLATED): the partial open dir sync is reachable
W_Partial == ~ENABLED OpenPartial
=============================================================================
