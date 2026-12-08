------------------------------ MODULE Reconcile ------------------------------
(* The next turn's reconcile of a refused turn's pending projection.         *)
(* Extends PersistAck (turn N: ack times out into Indeterminate, pending     *)
(* stays, the blocking write lands late or never). Cites path:line@6927f506  *)
(* under crates/codegen/.                                                    *)
(*  persistence worker is serial: each PersistenceMsg is awaited inline       *)
(*    (xai-grok-shell/src/session/persistence.rs:2249-2256), so a chat append *)
(*    queued after the timed-out write runs only after that write finished    *)
(*  projection msg flushes queued chat first: flush_and_sync (:2251, :2052-2056) *)
(*    returns a prior NotCommitted append error (:1772-1783), so memory items *)
(*    that were pushed are in the chat file before any CAS, or the CAS is not *)
(*    run (Persistence)                                                       *)
(*  late landing materializes: authority rename (jsonl/mod.rs:2210), recover  *)
(*    (:2216): chat == before -> after image (:3802-3813), marker (:3843),    *)
(*    authority.required (:4347)                                              *)
(*  ordinary append after that: lock_append -> HistoryIoLocks "ordinary"      *)
(*    (:717-718, :4434-4435) -> s3_before_ordinary returns Ok on a matching   *)
(*    marker (:4398-4408); chat = after image ++ new items                    *)
(*  next prompt: push_user_messages_batch_and_ack (turn.rs:1308-1311) BEFORE  *)
(*    register_native_history_owner (turn.rs:3269)                            *)
(*  registration: reconcile (xai-chat-state actor/mod.rs:1257), then disk     *)
(*    read (:1258-1264) and checkpoint.matches_history(memory) (:1268-1270),  *)
(*    a PREFIX check (persistence.rs:2727-2736); any Err -> owner_refused     *)
(*    (turn.rs:3273)                                                          *)
(*  reconcile today (actor/mod.rs:1324-1365): re-send the same staged write   *)
(*    (:1335); compare ack with the staged write only (:1340-1351), never     *)
(*    with memory; adopt durable_after (:1353), clear pending (:1363)         *)
(*    - landed late: idempotent path (jsonl/mod.rs:1978-2043) -> recover      *)
(*      (:2041) -> matching marker -> s3_finish_materialized (:3784-3785),    *)
(*      which never compares the chat file (:4314-4361) -> Ok -> ack          *)
(*    - never landed: CAS; a grown chat file fails the bounded read           *)
(*      (workflow/store.rs:318-325) -> StaleHistory (jsonl/mod.rs:2077-2087)  *)
(*  pending is cleared only at actor/mod.rs:1363, :1546                       *)
EXTENDS PersistAck

CONSTANTS
  RECON,      \* "none": PersistAck as committed (counts identical)
              \* "today": 6927f506 as cited above
              \* "add38": apex add38 4-way check at reconcile (actor/mod.rs:1329)
              \* "rebase": add38 + landed and chat == after ++ memory's new items -> adopt
              \*           after ++ those items (formal's proposal)
              \* mutants: "m_clearlanded" clear pending although the write landed;
              \*   "m_divadopt" landed-but-diverged treated as adopt; "m_redrive" re-drive when
              \*   memory moved on; "m_noclear" never clear on a grown file (never landed);
              \*   "m_dropatrefusal" drop pending when the turn is refused
  MaxPrompt,  \* next-turn items pushed after the refusal
  MaxReg      \* refused reconcile attempts explored

VARIABLES
  mbase,   \* memory relative to the pending projection: "before" | "after"
  cbase,   \* chat file relative to it: "before" | "after"
  nx,      \* items memory holds after its base
  cx,      \* items the chat file holds after its base
  pushed,  \* ghost: items pushed (and acked) since the refusal
  regfail  \* refused reconcile / registration attempts

rv == <<mbase, cbase, nx, cx, pushed, regfail>>
allR == <<allv, rv>>

InitR == InitA /\ mbase = "before" /\ cbase = "before" /\ nx = 0 /\ cx = 0 /\ pushed = 0 /\ regfail = 0

ON == RECON # "none"

\* PersistAck adopts reset the relation (nothing pending)
AdoptA == (AckInTime \/ Ack2) /\ mbase' = "before" /\ cbase' = "before" /\ UNCHANGED <<nx, cx, pushed, regfail>>

\* late landing materializes the after image (cx = 0: no append can run while bg runs)
BgLandR ==
  /\ BgLand
  /\ cbase' = IF ON /\ cx = 0 THEN "after" ELSE cbase
  /\ UNCHANGED <<mbase, nx, cx, pushed, regfail>>

\* restart: memory reloads from the chat file
CrashR ==
  /\ Crash
  /\ IF ON THEN mbase' = cbase /\ nx' = cx ELSE UNCHANGED <<mbase, nx>>
  /\ UNCHANGED <<cbase, cx, pushed, regfail>>

\* turn N+1 prompt, persisted and acked before registration (turn.rs:1308-1311 < :3269)
NextPrompt ==
  /\ ON /\ pc = "failed" /\ ap = "idle" /\ bg # "run" /\ pushed < MaxPrompt
  /\ nx' = nx + 1 /\ cx' = cx + 1 /\ pushed' = pushed + 1
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, regfail>>

Moved == nx > 0                     \* history_boundary(memory) # commit.before.boundary
ChatIsAfter == cbase = "after" /\ cx = 0
ChatIsAfterPlusMem == cbase = "after" /\ cx = nx

\* reconcile adopts durable_after (:1353): memory := after image; keep = items kept after it
AdoptR(keep, fresh) ==
  /\ mg' = IF fresh THEN mg + 1 ELSE dg
  /\ dg' = IF fresh THEN dg + 1 ELSE dg
  /\ ackg' = mg' /\ md' = TRUE /\ pend' = FALSE /\ bg' = "idle"
  /\ mbase' = "after" /\ cbase' = "after" /\ nx' = keep
  /\ UNCHANGED <<pc, hist, disc, prep, landed, lands, divs, iters, retries, quiet, last>>
  /\ UNCHANGED <<refs, dretries, nats, ap, code, crashA, cx, pushed, regfail>>

\* clear pending without adopting
ClearR ==
  /\ pend' = FALSE /\ bg' = "idle"
  /\ UNCHANGED vars /\ UNCHANGED <<ap, code, ackg, crashA>> /\ UNCHANGED rv

\* refused: registration fails (owner_refused, turn.rs:3273), pending stays
RefuseR ==
  /\ regfail < MaxReg /\ regfail' = regfail + 1
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, nx, cx, pushed>>

\* today: re-drive, no memory check
Redrive ==
  IF bg = "landed" THEN AdoptR(0, FALSE)                \* idempotent + marker short-circuit: Ok
  ELSE IF cx = 0 THEN AdoptR(0, TRUE)                   \* CAS passes, lands, materializes
  ELSE RefuseR                                          \* grown file: StaleHistory

ReconAct ==
  CASE RECON = "today"     -> Redrive
    [] RECON = "m_redrive" -> Redrive
    [] OTHER ->
       IF ~Moved THEN Redrive                                           \* case 1
       ELSE IF bg = "never"                                             \* case 2: superseded
         THEN IF RECON = "m_noclear" THEN RefuseR ELSE ClearR
       ELSE IF RECON = "m_clearlanded" THEN ClearR
       ELSE IF ChatIsAfter THEN AdoptR(nx, FALSE)                       \* case 3
       ELSE IF RECON = "rebase" /\ ChatIsAfterPlusMem THEN AdoptR(nx, FALSE)
       ELSE IF RECON = "m_divadopt" THEN AdoptR(0, FALSE)
       ELSE RefuseR                                                     \* case 4: repair path

ReconcileR ==
  IF RECON = "none" THEN Reconcile /\ UNCHANGED rv
  ELSE /\ pc = "failed" /\ ap = "idle" /\ pend /\ bg \in {"landed", "never"} /\ ~Slow
       /\ ReconAct

\* m_dropatrefusal: the refusal drops pending (apex M-c31)
DropAtRefusal ==
  /\ RECON = "m_dropatrefusal" /\ pc = "failed" /\ last = "indeterminate" /\ pend
  /\ pend' = FALSE
  /\ UNCHANGED vars /\ UNCHANGED <<ap, bg, code, ackg, crashA>> /\ UNCHANGED rv

BaseR == BaseA /\ UNCHANGED rv
StartR == Start /\ UNCHANGED rv
AckEarlyR == AckEarly /\ UNCHANGED rv
Timeout1R == Timeout1 /\ UNCHANGED rv
Timeout2R == Timeout2 /\ UNCHANGED rv
BgNeverR == BgNever /\ UNCHANGED rv

NextR ==
  \/ BaseR \/ StartR \/ AckEarlyR \/ Timeout1R \/ Timeout2R \/ BgNeverR
  \/ AdoptA \/ BgLandR \/ CrashR \/ ReconcileR \/ NextPrompt \/ DropAtRefusal

SpecR == InitR /\ [][NextR]_allR /\ WF_allR(NextR)

\* ---- invariants ----
\* every item pushed since the refusal is still in memory (only a crash reload may rebuild
\* memory, and it rebuilds it from the chat file, which has them)
NoLostMemoryItem == nx = pushed
\* nothing pending (and no write in flight): memory and the chat file agree
MemChatAgree == (~pend /\ bg # "run") => (mbase = cbase /\ nx = cx)
\* ---- witnesses (expected VIOLATED) ----
W_Wedge == ~(pend /\ regfail = MaxReg)
W_Moved == ~(pend /\ Moved)
\* ---- liveness ----
PendClears == pend ~> ~pend
=============================================================================
