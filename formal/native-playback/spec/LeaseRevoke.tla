---------------------------- MODULE LeaseRevoke ----------------------------
(* kp-ih: capture lease view revocation vs a slow capture write (PR #47, fix 15f99cdc).
   Code map @ff7dfb88:
   - capture build reads lease.view_authorized()       persistence.rs:3820 (reserve :3833)
   - record field authorized_at_evidence               persistence.rs:2963
   - actor capture write, 30 s limit                   mutations.rs:502-503
   - pending_primary after Applied                     mutations.rs:533-534 -> persistence.rs:2984-3022
       base (58dc9ba7): re-reads the live lease flag (persistence.rs:2962@58dc9ba7)
       fix: uses record.authorized_at_evidence (persistence.rs:3013)
   - actor timeout -> sticky Indeterminate             mutations.rs:542-546
   - shell evidence ack 6 s, unavailable on timeout    sampling_events.rs:525-542
   - unowned evidence revokes the view                 sampling_events.rs:522-524
   - shell Committed resolution                        turn.rs:4155-4159 -> sampler_turn.rs:3370-3400
   - actor resolve: sticky / pending / authorized()    mutations.rs:582-590, persistence.rs:3225-3236
   - resolve write 5 s limit                           mutations.rs:615-616, :648-657
   - in-process reload keeps sticky/leases             actor/mod.rs:1205-1227
   - process restart: NativeActorState::default (leases empty, next_lease 0) persistence.rs:166-191 *)
EXTENDS Naturals, FiniteSets

CONSTANTS MODE,        \* "base" | "fix" | "safe"
          MUT,         \* "none" | "CapTrue" | "ResIgnoreAuth" | "NoReserveGate" | "OrdOnly" | "AckEarly" | "ResIgnoreSticky"
          NL, MaxCrash, MaxReload

L == 1..NL
NoRec == [res |-> "none", auth |-> FALSE]
Idle == [st |-> "idle", l |-> 0, r |-> 0, auth |-> FALSE, kind |-> "none"]

VARIABLES cur, over, own, shellHas, noCap, rev, sInd, ack, endDone, resq, shellRes,
          evq, w, disk, mem, pend, pendRec, capRev, revRet, sticky, ord, nextOrd, epoch, lep,
          clog, crashes, reloads

vars == <<cur, over, own, shellHas, noCap, rev, sInd, ack, endDone, resq, shellRes,
          evq, w, disk, mem, pend, pendRec, capRev, revRet, sticky, ord, nextOrd, epoch, lep,
          clog, crashes, reloads>>

Init == /\ cur = 0 /\ over = {} /\ own = {} /\ shellHas = {} /\ noCap = {}
        /\ rev = {} /\ sInd = {} /\ ack = [l \in L |-> "none"] /\ endDone = {}
        /\ resq = {} /\ shellRes = [l \in L |-> "none"] /\ evq = {} /\ w = Idle
        /\ disk = [l \in L |-> NoRec] /\ mem = [l \in L |-> NoRec]
        /\ pend = [l \in L |-> "none"] /\ pendRec = [l \in L |-> 0]
        /\ capRev = [l \in L |-> FALSE] /\ revRet = [l \in L |-> FALSE] /\ sticky = FALSE
        /\ ord = [l \in L |-> 0] /\ nextOrd = 0 /\ epoch = 0 /\ lep = [l \in L |-> 0]
        /\ clog = {} /\ crashes = 0 /\ reloads = 0

WaitToErr(l) == ack' = IF ack[l] = "wait" THEN [ack EXCEPT ![l] = "err"] ELSE ack

\* begin_native_primary_capture; the shell either gets the lease or times out (5 s) -> no-capture
Begin(l) == /\ l = cur + 1 /\ (cur = 0 \/ cur \in over) /\ ~sticky
            /\ cur' = l /\ own' = own \cup {l} /\ ord' = [ord EXCEPT ![l] = nextOrd + 1]
            /\ nextOrd' = nextOrd + 1 /\ lep' = [lep EXCEPT ![l] = epoch]
            /\ \/ shellHas' = shellHas \cup {l} /\ UNCHANGED noCap
               \/ noCap' = noCap \cup {l} /\ UNCHANGED shellHas
            /\ UNCHANGED <<over, rev, sInd, ack, endDone, resq, shellRes, evq, w, disk, mem,
                           pend, pendRec, capRev, revRet, sticky, epoch, clog, crashes, reloads>>

\* shell drainer sends the Accepted attempt evidence; an unowned request revokes first
SendEvidence(l) == /\ l \in shellHas /\ ack[l] = "none"
                   /\ ack' = [ack EXCEPT ![l] = "wait"] /\ evq' = evq \cup {l}
                   /\ \/ UNCHANGED rev
                      \/ rev' = rev \cup {l}
                   /\ UNCHANGED <<cur, over, own, shellHas, noCap, sInd, endDone, resq, shellRes,
                                  w, disk, mem, pend, pendRec, capRev, revRet, sticky, ord, nextOrd,
                                  epoch, lep, clog, crashes, reloads>>

ShellAckTimeout(l) == /\ ack[l] = "wait"
                      /\ ack' = [ack EXCEPT ![l] = "to"] /\ sInd' = sInd \cup {l}
                      /\ UNCHANGED <<cur, over, own, shellHas, noCap, rev, endDone, resq, shellRes,
                                     evq, w, disk, mem, pend, pendRec, capRev, revRet, sticky, ord,
                                     nextOrd, epoch, lep, clog, crashes, reloads>>

\* actor builds the capture (reads the live view flag, reserves) and starts the write
Capture(l) == /\ l \in evq /\ w.st = "idle" /\ evq' = evq \ {l}
              /\ IF l \notin own
                 THEN /\ WaitToErr(l) /\ UNCHANGED <<w, capRev, revRet, sticky, sInd>>
                 ELSE IF l \in sInd /\ MUT /= "NoReserveGate"
                 THEN /\ sticky' = TRUE /\ WaitToErr(l) /\ UNCHANGED <<w, capRev, revRet, sInd>>
                 ELSE /\ w' = [st |-> "fly", l |-> l, r |-> l,
                               auth |-> (l \notin rev \/ MUT = "CapTrue"), kind |-> "cap"]
                      /\ capRev' = [capRev EXCEPT ![l] = l \in rev]
                      /\ UNCHANGED <<ack, sticky, sInd>>
              /\ UNCHANGED <<cur, over, own, shellHas, noCap, rev, endDone, resq, shellRes,
                             disk, mem, pend, pendRec, revRet, ord, nextOrd, epoch, lep, clog, crashes, reloads>>

\* the write lands on disk (possibly after the actor or the shell gave up)
Land == /\ w.st \in {"fly", "orphan"}
        /\ disk' = [disk EXCEPT ![w.r] = IF w.kind = "cap"
                                          THEN [res |-> "Pending", auth |-> w.auth]
                                          ELSE [res |-> "Committed", auth |-> w.auth]]
        /\ w' = IF w.st = "orphan" THEN Idle ELSE [w EXCEPT !.st = "landed"]
        /\ UNCHANGED <<cur, over, own, shellHas, noCap, rev, sInd, ack, endDone, resq, shellRes,
                       evq, mem, pend, pendRec, capRev, revRet, sticky, ord, nextOrd, epoch, lep, clog,
                       crashes, reloads>>

LiveAuth(l) == l \notin rev
Trusted(l) == CASE MODE = "base" -> LiveAuth(l) = w.auth
              [] MODE = "fix"  -> TRUE
              [] MODE = "safe" -> lep[l] = epoch /\ (LiveAuth(l) \/ l \in sInd \/ capRev[l])
\* OrdOnly mutant: pending_primary matches on the lease ordinal only (not the request)
PendCands(l) == IF MUT = "OrdOnly"
                THEN {r \in L : ord[r] = ord[l] /\ disk[r].res = "Pending"}
                ELSE {r \in {l} : disk[r].res = "Pending"}

\* Applied ack returns within 30 s
Return == /\ (w.st = "landed" \/ (MUT = "AckEarly" /\ w.st = "fly"))
          /\ LET l == w.l IN
             IF w.kind = "cap" THEN
               IF ~Trusted(l)
               THEN \* base: InvalidReference via `?`: memory not installed, no sticky (mutations.rs:534)
                    \* safe: fail closed (sticky)
                    /\ sticky' = (MODE = "safe" \/ sticky) /\ WaitToErr(l)
                    /\ w' = IF w.st = "fly" THEN [w EXCEPT !.st = "orphan"] ELSE Idle
                    /\ UNCHANGED <<mem, pend, pendRec, revRet>>
               ELSE \E r \in PendCands(l) \cup (IF MUT = "AckEarly" THEN {l} ELSE {}) :
                    /\ mem' = [mem EXCEPT ![l] = disk[l]]
                    /\ pend' = [pend EXCEPT ![l] = IF disk[r].auth \/ (MUT = "AckEarly" /\ w.auth) THEN "T" ELSE "F"]
                    /\ pendRec' = [pendRec EXCEPT ![l] = r]
                    /\ revRet' = [revRet EXCEPT ![l] = l \in rev]
                    /\ ack' = IF ack[l] = "wait" THEN [ack EXCEPT ![l] = "ok"] ELSE ack
                    /\ w' = IF w.st = "fly" THEN [w EXCEPT !.st = "orphan"] ELSE Idle
                    /\ UNCHANGED sticky
             ELSE /\ mem' = [mem EXCEPT ![w.r] = disk[w.r]]
                  /\ pend' = [pend EXCEPT ![l] = "none"]
                  /\ shellRes' = IF shellRes[l] = "wait" THEN [shellRes EXCEPT ![l] = "ok"] ELSE shellRes
                  /\ w' = IF w.st = "fly" THEN [w EXCEPT !.st = "orphan"] ELSE Idle
                  /\ UNCHANGED <<sticky, ack, pendRec, revRet>>
          /\ UNCHANGED <<cur, over, own, shellHas, noCap, rev, sInd, endDone, resq, evq, disk,
                         capRev, ord, nextOrd, epoch, lep, clog, crashes, reloads>>
          /\ (w.kind = "cap" => UNCHANGED shellRes)
          /\ (w.kind = "res" => UNCHANGED <<>>)

\* actor write limit (30 s capture / 5 s resolve) -> sticky Indeterminate; the write may still land
ActorTimeout == /\ w.st \in {"fly", "landed"}
                /\ sticky' = TRUE
                /\ w' = IF w.st = "fly" THEN [w EXCEPT !.st = "orphan"] ELSE Idle
                /\ IF w.kind = "cap" THEN WaitToErr(w.l) /\ UNCHANGED shellRes
                   ELSE /\ shellRes' = IF shellRes[w.l] = "wait" THEN [shellRes EXCEPT ![w.l] = "err"] ELSE shellRes
                        /\ UNCHANGED ack
                /\ UNCHANGED <<cur, over, own, shellHas, noCap, rev, sInd, endDone, resq, evq, disk,
                               mem, pend, pendRec, capRev, revRet, ord, nextOrd, epoch, lep, clog, crashes, reloads>>

\* drainer: after the evidence handler returns, Completed releases and the unowned End revokes
ShellEnd(l) == /\ ack[l] \in {"ok", "err", "to"} /\ l \notin endDone
               /\ endDone' = endDone \cup {l} /\ rev' = rev \cup {l}
               /\ UNCHANGED <<cur, over, own, shellHas, noCap, sInd, ack, resq, shellRes, evq, w,
                              disk, mem, pend, pendRec, capRev, revRet, sticky, ord, nextOrd, epoch, lep,
                              clog, crashes, reloads>>

\* turn records the response and resolves Committed (turn.rs:4155), whatever the lease flag says
ShellResolve(l) == /\ l \in shellHas /\ ack[l] \in {"ok", "err", "to"} /\ shellRes[l] = "none"
                   /\ shellRes' = [shellRes EXCEPT ![l] = "wait"] /\ resq' = resq \cup {l}
                   /\ UNCHANGED <<cur, over, own, shellHas, noCap, rev, sInd, ack, endDone, evq, w,
                                  disk, mem, pend, pendRec, capRev, revRet, sticky, ord, nextOrd, epoch,
                                  lep, clog, crashes, reloads>>

ResErr(l) == shellRes' = [shellRes EXCEPT ![l] = "err"]
ActorResolve(l) ==
  /\ l \in resq /\ w.st = "idle" /\ resq' = resq \ {l}
  /\ IF l \notin own \/ (sticky /\ MUT /= "ResIgnoreSticky") \/ pend[l] = "none"
        \/ (pend[l] = "F" /\ MUT /= "ResIgnoreAuth") \/ disk[pendRec[l]].res /= "Pending"
     THEN ResErr(l) /\ UNCHANGED <<w, clog>>
     ELSE /\ w' = [st |-> "fly", l |-> l, r |-> pendRec[l], auth |-> pend[l] = "T", kind |-> "res"]
          /\ clog' = clog \cup {[by |-> l, rec |-> pendRec[l], revAtCap |-> capRev[pendRec[l]],
                                 revNow |-> l \in rev, shellTO |-> l \in sInd, revRet |-> revRet[l],
                                 links |-> pend[l] = "T", sticky |-> sticky]}
          /\ UNCHANGED shellRes
  /\ UNCHANGED <<cur, over, own, shellHas, noCap, rev, sInd, ack, endDone, evq, disk, mem, pend,
                 pendRec, capRev, revRet, sticky, ord, nextOrd, epoch, lep, crashes, reloads>>

TurnOver(l) == /\ l = cur /\ l \notin over
               /\ (l \in noCap \/ (shellRes[l] \in {"ok", "err"} /\ l \in endDone))
               /\ over' = over \cup {l}
               /\ UNCHANGED <<cur, own, shellHas, noCap, rev, sInd, ack, endDone, resq, shellRes,
                              evq, w, disk, mem, pend, pendRec, capRev, revRet, sticky, ord, nextOrd,
                              epoch, lep, clog, crashes, reloads>>

\* process restart: in-flight write lands or is lost; memory = disk; leases/ordinals reset
Crash == /\ crashes < MaxCrash
         /\ \E landed \in BOOLEAN :
              disk' = IF landed /\ w.st \in {"fly", "orphan"}
                      THEN [disk EXCEPT ![w.r] = IF w.kind = "cap"
                                                 THEN [res |-> "Pending", auth |-> w.auth]
                                                 ELSE [res |-> "Committed", auth |-> w.auth]]
                      ELSE disk
         /\ mem' = disk' /\ w' = Idle /\ own' = {} /\ shellHas' = {} /\ evq' = {} /\ resq' = {}
         /\ pend' = [l \in L |-> "none"] /\ pendRec' = [l \in L |-> 0] /\ sticky' = FALSE
         /\ nextOrd' = 0 /\ epoch' = epoch + 1 /\ crashes' = crashes + 1
         /\ over' = over \cup (IF cur = 0 THEN {} ELSE {cur})
         /\ ack' = [l \in L |-> IF ack[l] = "wait" THEN "err" ELSE ack[l]]
         /\ shellRes' = [l \in L |-> IF shellRes[l] = "wait" THEN "err" ELSE shellRes[l]]
         /\ endDone' = endDone \cup (IF cur = 0 THEN {} ELSE {cur})
         /\ UNCHANGED <<cur, noCap, rev, sInd, capRev, revRet, ord, lep, clog, reloads>>

\* in-process re-drive: reload_native_history_from_disk (mod.rs:1205-1227) replaces the checkpoint only
Reload == /\ reloads < MaxReload /\ w.st = "idle"
          /\ mem' = disk /\ reloads' = reloads + 1
          /\ UNCHANGED <<cur, over, own, shellHas, noCap, rev, sInd, ack, endDone, resq, shellRes,
                         evq, w, disk, pend, pendRec, capRev, revRet, sticky, ord, nextOrd, epoch, lep,
                         clog, crashes>>

Next == \/ \E l \in L : Begin(l) \/ SendEvidence(l) \/ ShellAckTimeout(l) \/ Capture(l)
                        \/ ShellEnd(l) \/ ShellResolve(l) \/ ActorResolve(l) \/ TurnOver(l)
        \/ Land \/ Return \/ ActorTimeout \/ Crash \/ Reload

Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ WF_vars(Land) /\ WF_vars(Return) /\ WF_vars(ActorTimeout)

TypeOK == /\ sticky \in BOOLEAN /\ w.st \in {"idle", "fly", "landed", "orphan"}
          /\ \A l \in L : pend[l] \in {"none", "T", "F"}

\* a commit uses only a record captured before revocation, by the same lease's own transaction
NoUseAfterRevoke == \A c \in clog : c.rec = c.by /\ ~c.revAtCap
\* no record is committed by two leases; a committed record belongs to its own lease
SingleOwner == /\ \A r \in L : Cardinality({c \in clog : c.rec = r}) <= 1
               /\ \A r \in L : disk[r].res = "Committed" => \E c \in clog : c.rec = r /\ c.by = r
\* an Applied ack (evidence or resolution) implies the write is durable
NoLostAck == \A l \in L : /\ ack[l] = "ok" => disk[l].res /= "none"
                          /\ shellRes[l] = "ok" => disk[l].res = "Committed"
\* the shell's no-capture turn has no record; a commit only follows the shell's Committed decision
ShellAgrees == \A l \in L : /\ l \in noCap => disk[l].res = "none"
                            /\ disk[l].res = "Committed" => shellRes[l] /= "none"
\* available actor state never silently lags disk (the base bug)
NoSilentDivergence == (~sticky /\ w.st = "idle") => \A l \in own : mem[l] = disk[l]
\* PersistAck Indeterminate rule: no commit decided while the actor is sticky-unavailable
SafeRefuse == \A c \in clog : ~c.sticky
\* revocation seen at ack-return time implies the same transaction's shell ack timed out
RevokeImpliesTimeout == (w.kind = "cap" /\ w.st = "landed" /\ w.l \in rev) =>
                          (w.l \in sInd \/ capRev[w.l])
SAFE == TypeOK /\ NoUseAfterRevoke /\ SingleOwner /\ NoLostAck /\ ShellAgrees
        /\ NoSilentDivergence /\ SafeRefuse /\ RevokeImpliesTimeout

WriteResolves == [](w.st /= "idle" => <>(w.st = "idle"))

\* witnesses (expected violated = reachable)
W_CommitAfterRevoke == ~\E c \in clog : c.revNow /\ c.links
W_CommitAfterShellTimeout == ~\E c \in clog : c.shellTO /\ c.links
W_SlowRevokeCommit == ~\E c \in clog : c.shellTO /\ c.links /\ c.revNow
\* the kp-ih case: revocation already visible when the Applied ack returned, still committed
W_RevokeBeforeReturnCommit == ~\E c \in clog : c.revRet /\ c.links
=============================================================================
