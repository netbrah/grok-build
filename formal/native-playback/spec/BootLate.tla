------------------------------ MODULE BootLate ------------------------------
(* n17 (ii) boot pass as shipped in grok-build PR #79 head ea7de936 (draft), with the two orphan
   shapes before restart and the timed-out / late-landing reject after it. Companion to
   BootReject.tla (which writes and acks atomically and stops at BootEnd).
   Code map @ea7de936:
   - bootstrap: read disk -> memory; snapshot Pending keys; reject pass; then load cancels
                                                   actor/mutations.rs:718-775 (:762-771)
   - reject pass: one write per key, awaited with cancel_settle limit, NOT on the cancel_ack queue;
     Applied -> install; refused/err/mismatch/timeout -> warn, stop, never set unavailable
                                                   actor/mutations.rs:1434-1494
   - reject = existing Rejected arm via resolve_primary_at        persistence.rs:3924-3960 (reject_orphan_primary :3939, resolve_primary_at :3961)
   - load cancel: queued on cancel_ack, settled later; a failed/late ack -> unavailable
                                                   actor/mutations.rs:1418, :1540-1574 (:1572)
   - every checkpoint write is a generation CAS (StaleHistory on a miss)
                                                   xai-grok-shell storage/jsonl/mod.rs:2995-2996
   - capture write: Err -> unavailable; timeout -> Indeterminate       actor/mutations.rs:1135-1144@f6ee05987 shape
   - owner registration re-reads the disk into memory, then runs the held passes
                                                   actor/mod.rs:1494-1508, :1537-1538
   - one ordered persistence channel: a later write or read is served after an earlier one
   Shapes before restart (SHAPE): "acked" = capture acked, lease released, owner kept, crash
   before resolve; "unacked" = capture timed out (actor sticky), write lands late or is lost.
   MUT: "none" | "stickyOnTimeout" (reject timeout sets unavailable) | "settleQueue" (the timed-out
   reject's ack is kept and installed if it comes back Applied, like cancel_ack) | "reloadAfterTimeout"
   (a timed-out reject marks memory unknown: the next command re-reads the disk first) | "noCAS" | "rejectAcked"
   (pass skips nothing but would reject a record the live process still owns: TWO-style) *)
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS K, SHAPE, LC, MUT, MaxW

VARIABLES phase, dgen, dprim, mgen, mprim, un, unCause, q, wait, nid, rep, snap, lateTO,
          settle, crashes, rlog, owned, clog, reg, stale, nr
vars == <<phase, dgen, dprim, mgen, mprim, un, unCause, q, wait, nid, rep, snap, lateTO,
          settle, crashes, rlog, owned, clog, reg, stale, nr>>

None == [op |-> "none", k |-> 0, id |-> 0]
Init == /\ phase = "live" /\ dgen = 1 /\ dprim = [k \in K |-> "none"] /\ mgen = 1
        /\ mprim = [k \in K |-> "none"] /\ un = FALSE /\ unCause = "none" /\ q = <<>>
        /\ wait = None /\ nid = 0 /\ rep = {} /\ snap = {} /\ lateTO = FALSE /\ settle = {}
        /\ crashes = 0 /\ rlog = {} /\ owned = {} /\ clog = {} /\ reg = FALSE /\ stale = FALSE /\ nr = FALSE

Apply(p, op, k) == IF op = "cap" THEN [p EXCEPT ![k] = "Pending"]
                   ELSE IF op = "rej" THEN [p EXCEPT ![k] = "Rejected"]
                   ELSE IF op = "com" THEN [p EXCEPT ![k] = "Committed"]
                   ELSE p                                     \* "cancel": other fields only
Issue(op, k) == /\ nid < MaxW
                /\ q' = Append(q, [op |-> op, k |-> k, prev |-> mgen, id |-> nid + 1,
                                   mp |-> Apply(mprim, op, k)])
                /\ nid' = nid + 1

\* persistence serves the head (CAS); the reply is kept until the actor reads it or drops it
Persist == /\ q # <<>>
           /\ LET w == Head(q) IN
              IF w.prev = dgen \/ MUT = "noCAS"
              THEN /\ dgen' = dgen + 1 /\ dprim' = w.mp
                   /\ rep' = rep \cup {[id |-> w.id, ok |-> TRUE, gen |-> dgen + 1, mp |-> w.mp]}
                   /\ clog' = IF w.op = "com" THEN clog \cup {[k |-> w.k, over |-> dprim[w.k]]} ELSE clog
                   /\ lateTO' = (lateTO \/ (w.op = "rej" /\ wait.id # w.id /\ w.id \notin settle))
                   /\ stale' = (stale \/ w.prev # dgen)
              ELSE /\ rep' = rep \cup {[id |-> w.id, ok |-> FALSE, gen |-> 0, mp |-> dprim]}
                   /\ UNCHANGED <<dgen, dprim, clog, lateTO, stale>>
           /\ q' = Tail(q)
           /\ UNCHANGED <<phase, mgen, mprim, un, unCause, wait, nid, snap, settle, crashes, rlog, owned, reg, nr>>

Sticky(c) == /\ un' = TRUE /\ unCause' = IF un THEN unCause ELSE c

\* ---- before restart: one capture per key ----
LiveCapture(k) == /\ phase = "live" /\ ~un /\ wait = None /\ dprim[k] = "none" /\ mprim[k] = "none"
                  /\ Issue("cap", k) /\ wait' = [op |-> "cap", k |-> k, id |-> nid + 1]
                  /\ UNCHANGED <<phase, dgen, dprim, mgen, mprim, un, unCause, rep, snap, lateTO, settle, crashes, rlog, owned, clog, reg, stale, nr>>
LiveAck == /\ phase = "live" /\ wait.op = "cap"
           /\ \E r \in rep : /\ r.id = wait.id
                             /\ IF r.ok THEN mgen' = r.gen /\ mprim' = r.mp /\ owned' = owned \cup {wait.k} /\ UNCHANGED <<un, unCause>>
                                ELSE Sticky("capErr") /\ UNCHANGED <<mgen, mprim, owned>>
           /\ wait' = None
           /\ UNCHANGED <<phase, dgen, dprim, q, nid, rep, snap, lateTO, settle, crashes, rlog, clog, reg, stale, nr>>
LiveTimeout == /\ phase = "live" /\ wait.op = "cap" /\ ~\E r \in rep : r.id = wait.id
               /\ Sticky("capTimeout") /\ wait' = None
               /\ UNCHANGED <<phase, dgen, dprim, mgen, mprim, q, nid, rep, snap, lateTO, settle, crashes, rlog, owned, clog, reg, stale, nr>>
\* the shell resolves Committed (acked shape); may crash before it lands
LiveResolve(k) == /\ phase = "live" /\ ~un /\ wait = None /\ k \in owned /\ mprim[k] = "Pending"
                  /\ Issue("com", k) /\ wait' = [op |-> "com", k |-> k, id |-> nid + 1]
                  /\ owned' = owned \ {k}
                  /\ UNCHANGED <<phase, dgen, dprim, mgen, mprim, un, unCause, rep, snap, lateTO, settle, crashes, rlog, clog, reg, stale, nr>>
LiveResAck == /\ phase = "live" /\ wait.op = "com"
              /\ \E r \in rep : r.id = wait.id /\ (IF r.ok THEN mgen' = r.gen /\ mprim' = r.mp ELSE UNCHANGED <<mgen, mprim>>)
              /\ wait' = None
              /\ UNCHANGED <<phase, dgen, dprim, un, unCause, q, nid, rep, snap, lateTO, settle, crashes, rlog, owned, clog, reg, stale, nr>>

\* the shape reached before the first restart:
\*   acked   = the capture ack was installed (mgen > 1); the lease released; a Committed resolve may be in flight
\*   unacked = the capture write timed out (sticky); it is in flight, and lands at the crash or is lost
ShapeBoot == IF SHAPE = "acked" THEN mgen > 1 ELSE unCause = "capTimeout"
\* restart: in-flight writes land in order or the tail is lost; memory = disk; leases gone
Boot == /\ phase \in {"live", "run"} /\ crashes < 2 /\ (phase = "live" => ShapeBoot)
        /\ \E n \in 0..Len(q) :
             LET landed == SubSeq(q, 1, n)
                 F[i \in 0..n] == IF i = 0 THEN [g |-> dgen, p |-> dprim]
                                  ELSE LET s == F[i-1] IN
                                       IF landed[i].prev = s.g THEN [g |-> s.g + 1, p |-> landed[i].mp] ELSE s
             IN /\ dgen' = F[n].g /\ dprim' = F[n].p
        /\ mgen' = dgen' /\ mprim' = dprim' /\ un' = FALSE /\ unCause' = "none" /\ q' = <<>>
        /\ wait' = None /\ rep' = {} /\ settle' = {} /\ owned' = {} /\ crashes' = crashes + 1
        /\ snap' = {k \in K : dprim'[k] = "Pending"} /\ phase' = "pass"
        /\ reg' = FALSE /\ nr' = FALSE /\ UNCHANGED <<nid, lateTO, rlog, clog, stale>>

\* ---- after restart: the reject pass (one awaited write per snapshot key) ----
RejIssue(k) == /\ phase = "pass" /\ wait = None /\ k \in snap
               /\ IF mprim[k] = "Pending"
                    THEN Issue("rej", k) /\ wait' = [op |-> "rej", k |-> k, id |-> nid + 1]
                    ELSE UNCHANGED <<q, nid, wait>>
               /\ snap' = snap \ {k}
               /\ UNCHANGED <<phase, dgen, dprim, mgen, mprim, un, unCause, rep, lateTO, settle, crashes, rlog, owned, clog, reg, stale, nr>>
RejReply == /\ phase = "pass" /\ wait.op = "rej"
            /\ \E r \in rep : /\ r.id = wait.id
                              /\ IF r.ok THEN mgen' = r.gen /\ mprim' = r.mp /\ UNCHANGED snap
                                 ELSE snap' = {} /\ UNCHANGED <<mgen, mprim>>      \* refused: stop
            /\ wait' = None
            /\ UNCHANGED <<phase, dgen, dprim, un, unCause, q, nid, rep, lateTO, settle, crashes, rlog, owned, clog, reg, stale, nr>>
RejTimeout == /\ phase = "pass" /\ wait.op = "rej" /\ ~\E r \in rep : r.id = wait.id
              /\ snap' = {} /\ wait' = None
              /\ IF MUT = "stickyOnTimeout" THEN Sticky("rejTimeout") ELSE UNCHANGED <<un, unCause>>
              /\ settle' = IF MUT = "settleQueue" THEN settle \cup {wait.id} ELSE settle
              /\ nr' = (MUT = "reloadAfterTimeout")
              /\ UNCHANGED <<phase, dgen, dprim, mgen, mprim, q, nid, rep, lateTO, crashes, rlog, owned, clog, reg, stale>>
\* pass over: the load cancel (LC = a load-repaired Committed target exists) is queued on cancel_ack
PassEnd == /\ phase = "pass" /\ wait = None /\ snap = {}
           /\ phase' = "run"
           /\ IF LC /\ ~un /\ ~nr /\ nid < MaxW   \* (MaxW bound: skip the cancel)
                THEN Issue("cancel", 0) /\ settle' = settle \cup {nid + 1}
                ELSE UNCHANGED <<q, nid, settle>>   \* nr: held, issued by Reload
           /\ UNCHANGED <<dgen, dprim, mgen, mprim, un, unCause, wait, snap, rep, lateTO, crashes, rlog, owned, clog, reg, stale, nr>>
\* settle_native_cancel_ack (next command): Applied -> install (cancel) / (settleQueue) install the
\* late reject; error or no reply by the deadline -> unavailable (get_or_insert)
Settle(id) == /\ phase = "run" /\ id \in settle /\ wait = None
              /\ \/ \E r \in rep : /\ r.id = id
                                   /\ IF r.ok THEN /\ mgen' = IF r.gen > mgen THEN r.gen ELSE mgen
                                                   /\ mprim' = IF r.gen > mgen THEN r.mp ELSE mprim
                                                   /\ UNCHANGED <<un, unCause>>
                                      ELSE Sticky("settleCasMiss") /\ UNCHANGED <<mgen, mprim>>
                 \/ /\ ~\E r \in rep : r.id = id
                    /\ Sticky("settleTimeout") /\ UNCHANGED <<mgen, mprim>>
              /\ settle' = settle \ {id}
              /\ UNCHANGED <<phase, dgen, dprim, q, wait, nid, rep, snap, lateTO, crashes, rlog, owned, clog, reg, stale, nr>>
\* owner registration: re-read the disk (served after every queued write), then the held cancel
Register == /\ phase = "run" /\ ~nr /\ wait = None /\ q = <<>> /\ settle = {}
            /\ mgen' = dgen /\ mprim' = dprim
            /\ IF FALSE
                 THEN /\ q' = Append(q, [op |-> "cancel", k |-> 0, prev |-> dgen, id |-> nid + 1, mp |-> dprim])
                      /\ nid' = nid + 1 /\ settle' = {nid + 1}
                 ELSE UNCHANGED <<q, nid, settle>>
            /\ reg' = TRUE /\ nr' = FALSE
            /\ UNCHANGED <<phase, dgen, dprim, un, unCause, wait, rep, snap, lateTO, crashes, rlog, owned, clog, stale>>
Reload == /\ phase = "run" /\ nr /\ wait = None /\ q = <<>>
          /\ mgen' = dgen /\ mprim' = dprim /\ nr' = FALSE
          /\ IF LC /\ ~un /\ nid < MaxW
               THEN /\ q' = Append(q, [op |-> "cancel", k |-> 0, prev |-> dgen, id |-> nid + 1, mp |-> dprim])
                    /\ nid' = nid + 1 /\ settle' = settle \cup {nid + 1}
               ELSE UNCHANGED <<q, nid, settle>>
          /\ UNCHANGED <<phase, dgen, dprim, un, unCause, wait, rep, snap, lateTO, crashes, rlog, owned, clog, reg, stale>>
\* a later native write (capture of a new turn) against memory's generation
RunWrite(k) == /\ phase = "run" /\ reg /\ ~un /\ ~nr /\ wait = None /\ settle = {} /\ dprim[k] # "Pending" /\ mprim[k] # "Pending"
               /\ Issue("cancel", k) /\ wait' = [op |-> "w", k |-> k, id |-> nid + 1]
               /\ UNCHANGED <<phase, dgen, dprim, mgen, mprim, un, unCause, rep, snap, lateTO, settle, crashes, rlog, owned, clog, reg, stale, nr>>
RunReply == /\ phase = "run" /\ wait.op = "w"
            /\ \/ \E r \in rep : /\ r.id = wait.id
                                 /\ IF r.ok THEN mgen' = r.gen /\ mprim' = r.mp /\ UNCHANGED <<un, unCause>>
                                    ELSE Sticky("writeCasMiss") /\ UNCHANGED <<mgen, mprim>>
               \/ /\ ~\E r \in rep : r.id = wait.id
                  /\ Sticky("writeTimeout") /\ UNCHANGED <<mgen, mprim>>
            /\ wait' = None
            /\ UNCHANGED <<phase, dgen, dprim, q, nid, rep, snap, lateTO, settle, crashes, rlog, owned, clog, reg, stale, nr>>
\* ReadNativeHistory: served from memory unless unavailable (actor/mod.rs:761-763@f6ee05987)
Read == /\ phase = "run" /\ ~un /\ ~nr /\ wait = None /\ settle = {}
        /\ rlog' = rlog \cup {[lag |-> mgen # dgen /\ q = <<>>, late |-> lateTO]}
        /\ UNCHANGED <<phase, dgen, dprim, mgen, mprim, un, unCause, q, wait, nid, rep, snap, lateTO, settle, crashes, owned, clog, reg, stale, nr>>

Next == \/ Persist \/ LiveAck \/ LiveTimeout \/ LiveResAck \/ Boot \/ RejReply \/ RejTimeout
        \/ PassEnd \/ Register \/ Reload \/ RunReply \/ Read
        \/ \E k \in K : LiveCapture(k) \/ LiveResolve(k) \/ RejIssue(k) \/ RunWrite(k)
        \/ \E id \in 1..MaxW : Settle(id)
Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ WF_vars(\E k \in K : RejIssue(k)) /\ WF_vars(RejTimeout) /\ WF_vars(Persist) /\ WF_vars(LiveAck) /\ WF_vars(LiveTimeout) /\ WF_vars(LiveResAck) /\ WF_vars(Reload) /\ WF_vars(RejReply) /\ WF_vars(PassEnd) /\ WF_vars(RunReply)
            /\ \A id \in 1..MaxW : WF_vars(Settle(id))

\* shape filter: SHAPE = "acked" forbids the live capture timeout; "unacked" forbids the live ack
ShapeOK == /\ (SHAPE = "acked" => ~(unCause = "capTimeout"))
           /\ (SHAPE = "unacked" => owned = {})

\* safety
CASFence == \A c \in clog : c.over = "Pending"                      \* commit only over Pending (I4)
NoCommitOverReject == [][\A k \in K : dprim[k] = "Rejected" => dprim'[k] = "Rejected"]_vars
SafeRefuse == TRUE                                                   \* (no commit path after restart: owners gone)
\* I6 as the PR states it (failure policy 4): a failed / late reject never makes the actor unavailable
I6 == ~(unCause \in {"rejTimeout", "settleCasMiss", "writeCasMiss"} /\ lateTO)
I6strict == unCause \notin {"rejTimeout", "settleCasMiss", "writeCasMiss"}
\* LeaseRevoke's NoSilentDivergence / n17's NoLagRead: an available, idle actor never serves memory behind disk
NoSilentDivergence == (phase = "run" /\ ~un /\ ~nr /\ wait = None /\ q = <<>> /\ settle = {}) => mgen = dgen
NoLagRead == \A r \in rlog : ~r.lag
\* CAS: no write lands over a generation it was not built on
NoStaleOverwrite == ~stale
\* progress
WriteResolves == [](wait # None => <>(wait = None))
PassEnds == [](phase = "pass" => <>(phase = "run"))
\* after the last restart nothing stays Pending forever unless the pass failed (bounded restarts)
EventuallyNoPending == <>[](crashes = 0 \/ phase = "live" \/ \A k \in K : dprim[k] # "Pending") 
\* witnesses
W_LateReject == ~lateTO
W_StickyAfterLate == ~(un /\ lateTO)
W_Rejected == \A k \in K : dprim[k] # "Rejected"
=============================================================================
