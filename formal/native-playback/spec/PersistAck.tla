------------------------------ MODULE PersistAck ------------------------------
(* n4 gap: the projection persistence ack can time out into Indeterminate.   *)
(* Extends StaleHistoryRetry (unchanged) with the ack step of               *)
(* commit_native_history_projection at feat/native-playback 6927f506.       *)
(* Cites are path:line@6927f506 under crates/codegen/.                      *)
(*   ack wait   xai-chat-state/src/actor/mod.rs:1501-1509 5s timeout, Indeterminate on elapse *)
(*   2nd try    actor/mod.rs:1512-1521 once, only if native_owner_is_current, 5s again         *)
(*   pending    actor/mod.rs:1496-1500 set before the wait; cleared only on adopt :1546, :1363 *)
(*   bg write   xai-grok-shell/src/session/storage/jsonl/mod.rs:1961-2223 spawn_blocking; the  *)
(*              timeout drops the JoinHandle, the blocking task runs on (lands late or aborts) *)
(*   lock       jsonl/mod.rs:1967-1969 1000ms deadline, busy -> TimedOut (:3459) -> Indeterminate (:3506) *)
(*   idempotent jsonl/mod.rs:1978-2043 same transaction already authority -> re-sync, re-ack  *)
(*   cost       jsonl/mod.rs:2107-2127 every checkpoint.blobs entry -> s3_write_file; existing *)
(*              immutable blob is re-read + fsync + parent-dir fsync (:3531-3553); the map     *)
(*              carries every retained blob (persistence.rs:1890-1912 load into blobs)         *)
(*   mapping    xai-grok-shell/src/session/acp_session_impl/turn.rs:5405-5409: only            *)
(*              StaleHistoryRace / StaleHistoryDurable get their own code; Indeterminate ->    *)
(*              native_history_compound_refused, which the finalize match does not retry       *)
(*              (turn.rs:3510-3539, `Err(error) => return Err(error)` :3539); no budget spent  *)
(*   reconcile  actor/mod.rs:1324-1365, run by register_native_history_owner (:1257) and       *)
(*              ReconcileNativeHistoryProjection (:347-349): re-drives the pending write       *)
EXTENDS StaleHistoryRetry

CONSTANTS
  ACK,       \* "off": no ack step (== StaleHistoryRetry, counts byte-identical)
             \* "prod": 6927f506 as cited above
             \* mutant "m_retry": Indeterminate classed like a race and rebuilt (must break NoIndetRetry)
             \* mutant "m_early": memory adopts before the write landed (must break NoLostAck)
  COST,      \* "resync": each commit (re)syncs every retained blob (6927f506)
             \* "fix": each commit syncs only blobs not yet durable (the n4 fix shape, BlobDurable.tla)
  CAT,       \* blobs a successful primary commit adds (catalog schemas + search results)
  T,         \* blob syncs that fit in one 5s ack window
  LOAD,      \* TRUE: contention, any ack may time out; FALSE: times out iff cost > T
  MaxCrashA  \* process crashes (memory reloads from disk)

VARIABLES
  ap,      \* "idle" | "wait" (first 5s) | "wait2" (second 5s, mod.rs:1512-1521)
  bg,      \* blocking write task: "idle" | "run" | "landed" | "never"
  pend,    \* pending_projection is Some
  code,    \* last turn error code
  ackg,    \* ghost: highest generation memory adopted from an ack
  crashA

nv == <<ap, bg, pend, code, ackg, crashA>>
allv == <<vars, nv>>

Cost == IF COST = "resync" THEN (iters + 1) * CAT ELSE CAT
Slow == Cost > T
CanTimeOut == Slow \/ LOAD

\* turn.rs:5405-5409
Code(r) == IF r = "race" THEN "native_history_stale_race"
           ELSE IF r = "durable" THEN "native_history_stale_durable"
           ELSE "native_history_compound_refused"
\* turn.rs:3512-3538: the only retried codes
Retried(c) == c \in {"native_history_stale_race", "native_history_stale_durable"}

\* every CommitR2 guard passes (StaleHistoryRetry.tla:210-215)
SendOK ==
  /\ prep.h = hist /\ ~(DiskChecked /\ mg # dg) /\ prep.g = mg /\ prep.sendOk /\ mg = dg

InitA ==
  /\ Init
  /\ ap = "idle" /\ bg = "idle" /\ pend = FALSE /\ code = NONE /\ ackg = 0 /\ crashA = 0

\* base actions run only while the actor is not inside the ack await (inline await, one
\* command at a time). LateAck during the wait is not modelled (bound).
BaseA ==
  /\ ap = "idle"
  /\ \/ Build \/ Land \/ LateAck \/ Commit \/ NativeOK
     \/ (CommitR2 /\ IF ACK = "off" THEN TRUE ELSE ~SendOK)   \* IF, not \/: TLC would
                                                               \* expand both disjuncts
  /\ code' = IF pc' = "failed" /\ pc # "failed" THEN Code(last') ELSE code
  /\ UNCHANGED <<ap, bg, pend, ackg, crashA>>

\* all guards pass: stage pending (mod.rs:1496) and start the blocking write
Start ==
  /\ ACK # "off" /\ pc = "commit" /\ R2 /\ ap = "idle" /\ SendOK /\ bg # "run"
  /\ ap' = "wait" /\ bg' = "run" /\ pend' = TRUE
  /\ UNCHANGED vars /\ UNCHANGED <<code, ackg, crashA>>

\* CommitR2 success branch (StaleHistoryRetry.tla:218-223) on adopt (mod.rs:1535-1546)
Adopt(landsNow) ==
  /\ hist' = hist + 1 /\ mg' = mg + 1 /\ md' = TRUE
  /\ dg' = IF landsNow THEN dg + 1 ELSE dg
  /\ retries' = 0 /\ dretries' = 0 /\ quiet' = 0 /\ refs' = 0
  /\ iters' = iters + 1
  /\ pc' = IF iters + 1 < MaxIter THEN "build" ELSE "done"
  /\ disc' \in {disc, TRUE}
  /\ ackg' = mg + 1
  /\ ap' = "idle" /\ bg' = "idle" /\ pend' = FALSE
  /\ UNCHANGED <<prep, landed, lands, divs, last, nats, code, crashA>>

AckInTime ==
  /\ ap = "wait" /\ bg = "run" /\ ~Slow
  /\ Adopt(TRUE)

\* m_early: memory adopts while the write is still running
AckEarly ==
  /\ ACK = "m_early" /\ ap = "wait" /\ bg = "run"
  /\ hist' = hist + 1 /\ mg' = mg + 1 /\ md' = TRUE
  /\ retries' = 0 /\ dretries' = 0 /\ quiet' = 0 /\ refs' = 0
  /\ iters' = iters + 1
  /\ pc' = IF iters + 1 < MaxIter THEN "build" ELSE "done"
  /\ disc' \in {disc, TRUE}
  /\ ackg' = mg + 1 /\ ap' = "idle" /\ pend' = FALSE
  /\ UNCHANGED <<dg, prep, landed, lands, divs, last, nats, bg, code, crashA>>

\* Indeterminate out of the commit (mod.rs:1507-1508, :1519-1520, :1522)
Indet ==
  /\ last' = "indeterminate" /\ code' = Code("indeterminate")
  /\ ap' = "idle"
  /\ IF ACK = "m_retry" /\ retries < MaxRetry
       THEN retries' = retries + 1 /\ pc' = "build"
       ELSE UNCHANGED retries /\ pc' = "failed"           \* turn.rs:3539
  /\ UNCHANGED <<hist, disc, mg, dg, prep, landed, lands, divs, iters, quiet, md, refs, dretries, nats>>
  /\ UNCHANGED <<bg, pend, ackg, crashA>>

\* first 5s elapse; owner still current -> second attempt, else Indeterminate
Timeout1 ==
  /\ ap = "wait" /\ CanTimeOut
  /\ \/ /\ ap' = "wait2"
        /\ UNCHANGED vars /\ UNCHANGED <<bg, pend, code, ackg, crashA>>
     \/ Indet

\* second attempt: lock busy while the first task runs (jsonl:1967-1969 -> :3459 -> :3506),
\* or the re-run itself is slow
Timeout2 ==
  /\ ap = "wait2" /\ (bg = "run" \/ CanTimeOut)
  /\ Indet

\* second attempt acks: idempotent re-sync if landed (jsonl:1978-2043), full CAS if never
Ack2 ==
  /\ ap = "wait2" /\ bg \in {"landed", "never"} /\ ~Slow
  /\ Adopt(bg = "never")

\* the dropped blocking task finishes on its own (outside any ack window)
BgLand ==
  /\ bg = "run" /\ ap # "wait"
  /\ bg' = "landed" /\ dg' = dg + 1
  /\ UNCHANGED <<pc, hist, disc, mg, prep, landed, lands, divs, iters, retries, quiet, last>>
  /\ UNCHANGED <<md, refs, dretries, nats>>
  /\ UNCHANGED <<ap, pend, code, ackg, crashA>>

BgNever ==
  /\ bg = "run" /\ ap # "wait"
  /\ bg' = "never"
  /\ UNCHANGED vars /\ UNCHANGED <<ap, pend, code, ackg, crashA>>

\* next turn re-drives the pending write (mod.rs:1257 -> :1324-1365)
Reconcile ==
  /\ pc = "failed" /\ ap = "idle" /\ pend /\ bg \in {"landed", "never"} /\ ~Slow
  /\ mg' = IF bg = "landed" THEN dg ELSE mg + 1
  /\ dg' = IF bg = "landed" THEN dg ELSE dg + 1
  /\ ackg' = mg'
  /\ md' = TRUE /\ pend' = FALSE /\ bg' = "idle"
  /\ UNCHANGED <<pc, hist, disc, prep, landed, lands, divs, iters, retries, quiet, last>>
  /\ UNCHANGED <<refs, dretries, nats, ap, code, crashA>>

\* crash: in-flight write lost unless it landed; memory reloads from disk; the turn is over
Crash ==
  /\ crashA < MaxCrashA /\ ACK # "off"
  /\ crashA' = crashA + 1
  /\ bg' = IF bg = "run" THEN "never" ELSE bg
  /\ mg' = dg /\ md' = TRUE /\ ap' = "idle" /\ pend' = FALSE
  /\ pc' = IF pc \in {"failed", "done"} THEN pc ELSE "failed"
  /\ last' = IF pc \in {"failed", "done"} THEN last ELSE "crash"
  /\ code' = IF pc \in {"failed", "done"} THEN code ELSE "crash"
  /\ UNCHANGED <<hist, disc, dg, prep, landed, lands, divs, iters, retries, quiet>>
  /\ UNCHANGED <<refs, dretries, nats, ackg>>

NextA ==
  \/ BaseA
  \/ Start \/ AckInTime \/ AckEarly \/ Timeout1 \/ Timeout2 \/ Ack2
  \/ BgLand \/ BgNever \/ Reconcile \/ Crash

SpecA == InitA /\ [][NextA]_allv /\ WF_allv(NextA)

TypeOKA ==
  /\ pc \in {"build", "commit", "failed", "done"}
  /\ hist \in Nat /\ mg \in Nat /\ dg \in Nat /\ disc \in BOOLEAN
  /\ landed \in BOOLEAN /\ retries \in 0..MaxRetry /\ quiet \in 0..(MaxRetry + 1)
  /\ last \in {NONE, "snapshot", "mapping", "durable", "race", "rewrite", "plain", "defect",
               "indeterminate", "crash"}
  /\ md \in BOOLEAN /\ refs \in Nat /\ dretries \in 0..MaxRetry
  /\ ap \in {"idle", "wait", "wait2"} /\ bg \in {"idle", "run", "landed", "never"}
  /\ pend \in BOOLEAN /\ ackg \in Nat
  \* off: the ack variables never move
  /\ ACK = "off" => (ap = "idle" /\ bg = "idle" /\ ~pend /\ ackg = 0)

\* ---- invariants ----
\* Indeterminate is never rebuilt and spends no budget (turn.rs:3539)
NoIndetRetry == (last = "indeterminate" /\ ap = "idle") => pc = "failed"
\* the error code of a failed turn is the cited mapping, and only race/durable are retried
MappingSound ==
  /\ (pc = "failed" /\ last \notin {"crash"}) => code = Code(last)
  /\ (last = "indeterminate") => ~Retried(code)
\* every generation memory adopted from an ack is on disk, before and after any crash
NoLostAck == ackg <= dg
MemNotAhead == mg <= dg
\* MB_C1 restricted to stale refusals (an Indeterminate or crash failure is not a stale refusal)
MB_C1s == (last \notin {"indeterminate", "crash"}) => MB_C1

\* ---- witnesses (expected VIOLATED) ----
W_NoIndet == last # "indeterminate"
\* øp 12/12: Selected, refused at primary request #2 (one adopt before) with Indeterminate
W_Repro12 == ~(pc = "failed" /\ last = "indeterminate" /\ iters = 1)
W_LandedLate == ~(last = "indeterminate" /\ bg = "landed")
W_NeverLanded == ~(last = "indeterminate" /\ bg = "never" /\ pend)
W_Reconciled == ~(last = "indeterminate" /\ ~pend)

\* ---- liveness ----
\* every behaviour (no other writer, no load) is refused at request #2 with Indeterminate
Repro12 == <>(pc = "failed" /\ last = "indeterminate" /\ iters = 1)
\* with the fix cost every behaviour finishes
AllDone == <>(pc = "done")
=============================================================================
