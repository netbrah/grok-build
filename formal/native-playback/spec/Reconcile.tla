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
(* Rewrite (MaxRW, RWFAIL): compaction on a model switch (turn.rs:2854) and    *)
(*  pre-sampling auto-compaction (turn.rs:3116) run before registration        *)
(*  (:3269); retained prune runs on every user push (mutations.rs:1196-1207,   *)
(*  :1237, rewrite_history :131-136). replace_conversation (mutations.rs:      *)
(*  1425-1441) sets memory, queues ReplaceChatHistory (persistence.rs:2231-    *)
(*  2243; failure only warns), and bumps history_revision                      *)
(*  (note_native_history_change, mutations.rs:102-108); it never touches       *)
(*  pending_projection. The worker rewrites the chat file with write_jsonl     *)
(*  (jsonl/mod.rs:728-742) under HistoryIoLocks "ordinary", which passes on a  *)
(*  matching marker (:4398-4408), so the chat file diverges from the landed    *)
(*  authority. The only compaction guard reads capture leases with unretained  *)
(*  evidence (compaction.rs:3227-3231, actor/mod.rs:522-529), not              *)
(*  pending_projection.                                                        *)
(* Crash (XC): the process dies, a new one reloads                            *)
(*  - pending_projection lives in the actor's NativeState (xai-chat-state     *)
(*    persistence.rs:190), never serialized: lost; with None, reconcile is a  *)
(*    no-op (actor/mod.rs:1329-1331)                                          *)
(*  - memory is rebuilt from chat_history.jsonl: read_chat_history_sync_bounded *)
(*    (jsonl/mod.rs:1093-1100) takes HistoryIoLocks (:4420-4437), which runs  *)
(*    s3_recover_selected (:3737) first: authority renamed but chat still     *)
(*    before -> the after image is materialized (:3802-3813), so a write that *)
(*    crashed between rename (:2210) and materialization lands at restart     *)
(*    (CrashLandR); a write that never renamed is gone (Crash)                *)
(*  - blobs: the after image and every blob are written and fsynced before    *)
(*    the authority rename (s3_write_file :3523-3582, staging :2181-2183,     *)
(*    after image :2158-2170), so the landed write is durable on its own;     *)
(*    s3_cleanup keeps the authority's after image (:3908)                    *)
(*  - the prompt: PushUserMessagesBatchAndAck replies once the actor has      *)
(*    processed the items in memory (actor/mod.rs:393-398), the chat append   *)
(*    is queued to the serial worker (persistence.rs:2249-2256); a crash      *)
(*    before it runs loses the prompt (never durable, never a projection ack) *)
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
  MaxReg,     \* refused reconcile attempts explored
  MaxRW,      \* history rewrites (compaction, retained prune) explored after a refused turn
  RWFAIL,     \* TRUE: the chat-file replace of a rewrite may fail (persistence.rs:2231-2243 only warns)
  XC          \* TRUE: crash model of the 12/07 follow-up: a crash while the write is in
              \* flight can land at restart (CrashLandR); the next prompt is pushed to
              \* memory first and appended to the chat file later (PushMem, AppendPrompt),
              \* a crash drops an unappended prompt. FALSE: as committed in 7e20bcc8

VARIABLES
  mbase,   \* memory relative to the pending projection: "before" | "after"
  cbase,   \* chat file relative to it: "before" | "after"
  nx,      \* items memory holds after its base
  cx,      \* items the chat file holds after its base
  pushed,  \* ghost: items pushed (and acked) since the refusal
  regfail, \* refused reconcile / registration attempts
  plost,   \* ghost: prompts dropped by a crash before their append ran (XC)
  crashAt, \* ghost: bg at the time of the crash (XC), "none" before
  rwst,    \* rewrite: "none" | "queued" (memory rewritten, ReplaceChatHistory queued) | "ok" | "failed"
  rwn,     \* rewrites done
  rev      \* ghost: an adopt replaced a rewritten memory with the older after image, silently

rv == <<mbase, cbase, nx, cx, pushed, regfail, plost, crashAt, rwst, rwn, rev>>
allR == <<allv, rv>>

InitR == InitA /\ mbase = "before" /\ cbase = "before" /\ nx = 0 /\ cx = 0 /\ pushed = 0 /\ regfail = 0
         /\ plost = 0 /\ crashAt = "none" /\ rwst = "none" /\ rwn = 0 /\ rev = FALSE

ON == RECON # "none"

\* PersistAck adopts reset the relation (nothing pending)
AdoptA == (AckInTime \/ Ack2) /\ mbase' = "before" /\ cbase' = "before" /\ UNCHANGED <<nx, cx, pushed, regfail, plost, crashAt, rwst, rwn, rev>>

\* late landing materializes the after image (cx = 0: no append can run while bg runs)
BgLandR ==
  /\ BgLand
  /\ cbase' = IF ON /\ cx = 0 THEN "after" ELSE cbase
  /\ UNCHANGED <<mbase, nx, cx, pushed, regfail, plost, crashAt, rwst, rwn, rev>>

\* restart: memory reloads from the chat file
CrashR ==
  /\ Crash
  /\ IF ON THEN mbase' = cbase /\ nx' = cx ELSE UNCHANGED <<mbase, nx>>
  /\ IF XC THEN pushed' = cx /\ plost' = plost + (IF nx > cx THEN nx - cx ELSE 0) /\ crashAt' = bg
            ELSE UNCHANGED <<pushed, plost, crashAt>>
  /\ rwst' = "none" /\ UNCHANGED <<cbase, cx, regfail, rwn, rev>>

\* XC: crash while the blocking write is in flight, after the authority rename: the restart's
\* first history access recovers (s3_recover_selected) and materializes the after image
CrashLandR ==
  /\ XC /\ ON /\ bg = "run" /\ crashA < MaxCrashA /\ ACK # "off"
  /\ crashA' = crashA + 1
  /\ bg' = "landed" /\ dg' = dg + 1
  /\ mg' = dg + 1 /\ md' = TRUE /\ ap' = "idle" /\ pend' = FALSE
  /\ pc' = IF pc \in {"failed", "done"} THEN pc ELSE "failed"
  /\ last' = IF pc \in {"failed", "done"} THEN last ELSE "crash"
  /\ code' = IF pc \in {"failed", "done"} THEN code ELSE "crash"
  /\ UNCHANGED <<hist, disc, prep, landed, lands, divs, iters, retries, quiet>>
  /\ UNCHANGED <<refs, dretries, nats, ackg>>
  /\ mbase' = "after" /\ cbase' = "after" /\ nx' = 0 /\ cx' = 0 /\ pushed' = 0
  /\ crashAt' = "run" /\ rwst' = "none" /\ UNCHANGED <<regfail, plost, rwn, rev>>

\* turn N+1 prompt, persisted and acked before registration (turn.rs:1308-1311 < :3269)
NextPrompt ==
  /\ ON /\ ~XC /\ rwst # "queued" /\ pc = "failed" /\ ap = "idle" /\ bg # "run" /\ pushed < MaxPrompt
  /\ nx' = nx + 1 /\ cx' = cx + 1 /\ pushed' = pushed + 1
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, regfail, plost, crashAt, rwst, rwn, rev>>

\* XC: the prompt reaches memory first (actor/mod.rs:393-398), the chat append is queued
PushMem ==
  /\ ON /\ XC /\ pc = "failed" /\ ap = "idle" /\ bg # "run" /\ pushed < MaxPrompt
  /\ nx' = nx + 1 /\ pushed' = pushed + 1
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, cx, regfail, plost, crashAt, rwst, rwn, rev>>

\* XC: the serial worker runs the append once the blocking write has finished
AppendPrompt ==
  /\ ON /\ XC /\ nx > cx /\ bg # "run" /\ rwst # "queued"
  /\ cx' = cx + 1
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, nx, pushed, regfail, plost, crashAt, rwst, rwn, rev>>

Moved == nx > 0 \/ mbase = "cmp"    \* history_boundary(memory) # commit.before.boundary
Rewritten == mbase = "cmp"          \* memory's first |before.items| no longer hash to before.boundary
FIXISH == RECON \in {"fix", "m_fixclear", "m_fixnoflush", "m_fixnocheck"}
GUARD3 == RECON = "rebase_g" \/ FIXISH
REB == RECON \in {"rebase", "rebase_g"} \/ FIXISH
ChatIsAfter == cbase = "after" /\ cx = 0
ChatIsAfterPlusMem == cbase = "after" /\ cx = nx

\* reconcile adopts durable_after (:1353): memory := after image; keep = items kept after it
AdoptR(keep, fresh) ==
  /\ mg' = IF fresh THEN mg + 1 ELSE dg
  /\ dg' = IF fresh THEN dg + 1 ELSE dg
  /\ ackg' = mg' /\ md' = TRUE /\ pend' = FALSE /\ bg' = "idle"
  /\ mbase' = "after" /\ cbase' = (IF fresh THEN "after" ELSE cbase) /\ nx' = keep
  /\ rev' = (rev \/ mbase = "cmp")
  /\ UNCHANGED <<pc, hist, disc, prep, landed, lands, divs, iters, retries, quiet, last>>
  /\ UNCHANGED <<refs, dretries, nats, ap, code, crashA, cx, pushed, regfail, plost, crashAt, rwst, rwn>>

\* clear pending without adopting
ClearR ==
  /\ pend' = FALSE /\ bg' = "idle"
  /\ UNCHANGED vars /\ UNCHANGED <<ap, code, ackg, crashA>> /\ UNCHANGED rv

\* refused: registration fails (owner_refused, turn.rs:3273), pending stays
RefuseR ==
  /\ regfail < MaxReg /\ regfail' = regfail + 1
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, nx, cx, pushed, plost, crashAt, rwst, rwn, rev>>

\* today: re-drive, no memory check
Redrive ==
  IF bg = "landed" THEN AdoptR(0, FALSE)                \* idempotent + marker short-circuit: Ok
  ELSE IF cx = 0 /\ cbase = "before" THEN AdoptR(0, TRUE)  \* CAS passes, lands, materializes
  ELSE RefuseR                                          \* grown file: StaleHistory

\* restart-equivalent resolution: drop pending, memory := what the chat file holds, the staged
\* write (landed) is the disk authority; the checkpoint is re-read from disk
\* (reload_native_history_from_disk, actor/mod.rs:1205-1222)
ReloadR ==
  /\ pend' = FALSE /\ bg' = "idle"
  /\ mbase' = cbase /\ nx' = cx
  /\ mg' = IF bg = "landed" THEN dg ELSE mg
  /\ UNCHANGED <<pc, hist, disc, dg, prep, landed, lands, divs, iters, retries, quiet, last, md>>
  /\ UNCHANGED <<refs, dretries, nats>> /\ UNCHANGED <<ap, code, ackg, crashA>>
  /\ UNCHANGED <<cbase, cx, pushed, regfail, plost, crashAt, rwst, rwn, rev>>

FixRewritten == FIXISH /\ (Rewritten \/ RECON = "m_fixnocheck")

ReconAct ==
  CASE RECON = "today"     -> Redrive
    [] RECON = "m_redrive" -> Redrive
    [] OTHER ->
       IF ~Moved THEN Redrive                                           \* case 1
       ELSE IF bg = "never"                                             \* case 2: superseded
         THEN IF RECON = "m_noclear" THEN RefuseR
              ELSE IF FixRewritten THEN (IF RECON = "m_fixclear" THEN ClearR ELSE ReloadR)
              ELSE ClearR
       ELSE IF RECON = "m_clearlanded" THEN ClearR
       ELSE IF FixRewritten THEN (IF RECON = "m_fixclear" THEN ClearR ELSE ReloadR)
       ELSE IF ChatIsAfter /\ ~(GUARD3 /\ Rewritten) THEN AdoptR(nx, FALSE)   \* case 3
       ELSE IF REB /\ ChatIsAfterPlusMem /\ ~(GUARD3 /\ Rewritten) THEN AdoptR(nx, FALSE)
       ELSE IF RECON = "m_divadopt" THEN AdoptR(0, FALSE)
       ELSE RefuseR                                                     \* case 4: repair path

ReconcileR ==
  IF RECON = "none" THEN Reconcile /\ UNCHANGED rv
  ELSE /\ pc = "failed" /\ ap = "idle" /\ pend /\ bg \in {"landed", "never"} /\ ~Slow
       /\ (RECON = "m_fixnoflush" \/ ~XC \/ nx <= cx)  \* the projection msg flushes queued chat appends first (:2251)
       /\ rwst # "queued"       \* the queued ReplaceChatHistory runs before the re-send (serial worker)
       /\ ReconAct

\* m_dropatrefusal: the refusal drops pending (apex M-c31)
DropAtRefusal ==
  /\ RECON = "m_dropatrefusal" /\ pc = "failed" /\ last = "indeterminate" /\ pend
  /\ pend' = FALSE
  /\ UNCHANGED vars /\ UNCHANGED <<ap, bg, code, ackg, crashA>> /\ UNCHANGED rv

\* a history rewrite before registration: compaction on a model switch (turn.rs:2854), pre-sampling
\* auto-compaction (turn.rs:3116) or retained prune on a user push (mutations.rs:1196-1207, :1237):
\* replace_conversation (mutations.rs:1425-1441) sets memory and queues ReplaceChatHistory
\* (persistence.rs:2231-2243, chat file rewritten by write_jsonl, jsonl/mod.rs:728-742); it never
\* touches pending_projection. Everything memory held (nx items) is covered by the rewrite.
RewriteMemR ==
  /\ ON /\ rwn < MaxRW /\ rwst = "none" /\ pend /\ pc = "failed" /\ ap = "idle" /\ nx <= cx
  /\ rwn' = rwn + 1 /\ rwst' = "queued"
  /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0
  /\ UNCHANGED allv /\ UNCHANGED <<cbase, cx, regfail, plost, crashAt, rev>>

\* the serial worker reaches it once the write has finished: the chat file becomes the new image
RewriteOkR ==
  /\ rwst = "queued" /\ bg # "run"
  /\ rwst' = "ok" /\ cbase' = "cmp" /\ cx' = 0
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, nx, pushed, regfail, plost, crashAt, rwn, rev>>

\* the replace fails (warn only): memory keeps the rewrite, the chat file does not
RewriteFailR ==
  /\ RWFAIL /\ rwst = "queued" /\ bg # "run" /\ pend
  /\ rwst' = "failed"
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, nx, cx, pushed, regfail, plost, crashAt, rwn, rev>>

BaseR == BaseA /\ UNCHANGED rv
StartR == Start /\ UNCHANGED rv
AckEarlyR == AckEarly /\ UNCHANGED rv
Timeout1R == Timeout1 /\ UNCHANGED rv
Timeout2R == Timeout2 /\ UNCHANGED rv
BgNeverR == BgNever /\ UNCHANGED rv

NextR ==
  \/ BaseR \/ StartR \/ AckEarlyR \/ Timeout1R \/ Timeout2R \/ BgNeverR
  \/ AdoptA \/ BgLandR \/ CrashR \/ CrashLandR \/ ReconcileR \/ NextPrompt \/ DropAtRefusal
  \/ PushMem \/ AppendPrompt \/ RewriteMemR \/ RewriteOkR \/ RewriteFailR

SpecR == InitR /\ [][NextR]_allR /\ WF_allR(NextR)

\* ---- invariants ----
\* every item pushed since the refusal is still in memory (only a crash reload may rebuild
\* memory, and it rebuilds it from the chat file, which has them)
NoLostMemoryItem == IF rwst = "failed" THEN nx >= pushed ELSE nx = pushed
\* items memory held at a rewrite are covered by it (replace_conversation is intentional,
\* mutations.rs:1425-1441; compaction_occurred marks the capture): pushed restarts at 0.
\* A failed replace may leave extra (older) items in memory after a reload: nx >= pushed.
\* an adopt never swaps a rewritten memory back for the older after image
NoSilentRevert == ~rev
\* nothing pending (and no write in flight): memory and the chat file agree
MemChatAgree == (~pend /\ bg # "run") => (mbase = cbase /\ (IF XC THEN nx >= cx ELSE nx = cx))
\* after any restart: nothing pending (pending_projection is memory-only), memory and the chat
\* file agree on the base, memory holds every item the process owes (the chat file's, plus
\* prompts pushed since), whichever RECON the process ran before the crash
PostCrashAgree == crashA >= 1 => (~pend /\ mbase = cbase /\ nx = pushed /\ nx >= cx)
\* ---- witnesses (expected VIOLATED) ----
W_Wedge == ~(pend /\ regfail = MaxReg)
W_Moved == ~(pend /\ Moved)
\* rewrite witnesses
W_CompQueued == ~(rwst = "queued" /\ bg = "run")                     \* queued behind the in-flight write
W_CompLanded == ~(rwst = "ok" /\ pend /\ bg = "landed")               \* after the late landing, chat replaced
W_CompFailed == ~(rwst = "failed" /\ pend /\ bg = "landed")            \* replace failed after the landing
W_CompWedge == ~(pend /\ regfail = MaxReg /\ rwst = "ok")             \* refused until restart
W_CompCrash == ~(rwn > 0 /\ crashA = 1 /\ cbase = "cmp" /\ mbase = "cmp" /\ ~pend)
\* witness for the committed crash action (XC = FALSE too): the write landed late (BgLandR),
\* then the process crashed (CrashR) before any prompt; pending is gone, memory = chat = after
W_CrashAfterLand == ~(crashA = 1 /\ cbase = "after" /\ mbase = "after" /\ ~pend /\ pushed = 0
                      /\ nx = 0 /\ pc = "failed" /\ last = "indeterminate")
\* XC witnesses: the crash interleavings are reachable
W_CrashLanded == crashAt # "landed"                       \* BgLand -> Crash
W_CrashLandedPrompt == ~(crashAt = "landed" /\ pushed = 1 /\ cx = 1 /\ nx = 1 /\ ~pend
                         /\ mbase = "after" /\ cbase = "after")   \* ... -> prompt after restart
W_CrashRun == ~(crashAt = "run" /\ cbase = "after")      \* crash in flight, lands at restart
W_WedgeCrash == ~(regfail = MaxReg /\ crashA = 1 /\ ~pend)  \* a restart ends the wedge
W_PromptLost == plost = 0                                 \* crash drops an unappended prompt
\* ---- liveness ----
PendClears == pend ~> ~pend
=============================================================================
