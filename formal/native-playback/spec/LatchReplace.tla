---------------------------- MODULE LatchReplace ----------------------------
(* pr75 v8 FINAL, code 33ea6267; M1 @6a0a2fa4 (gating; drafts 8e52a916, 8db470f2, d06068c4 kept as mutants) *)
(* who may write the backend nativeFormLatch. The backend REPLACES metadata  *)
(* on every PUT/POST (PLAN.md section 0 probe), so the last writer wins.     *)
(* Paths: crates/codegen/xai-grok-shell/src/ at 726a9b94.                    *)
(*   L     live latch of the one live session (turn.rs set, compaction.rs    *)
(*         clear, via PersistenceMsg::NativeFormLatch persistence.rs:2628-   *)
(*         2639)                                                             *)
(*   disk  that machine's summary.json latch; unp = unpersisted_native_form_ *)
(*         latch (D1, persistence.rs:1841, set at :2633)                     *)
(*   task  the live RemoteSync task-owned metadata latch (sync.rs           *)
(*         apply_native_form_latch :152-158); "off" = Local storage, no sync *)
(*   rem   the backend metadata latch; "R" = malformed (P1 raw)              *)
(* Values: "T" Some(d2=true), "F" Some(d2=false), "N" absent, "R" raw.       *)
(* ghosts: owed = a latch was set and no compaction cleared it since (the    *)
(* ruling 8.1 obligation, = NativePlayback latchedSinceCut); escaped = a     *)
(* Selected turn ran while owed; forced = a Selected vote forced Inactive;   *)
(* overForced = forced while not owed (over-latching); rawErased = a raw     *)
(* remote latch was replaced by a write the live session did not author.    *)
EXTENDS Naturals

CONSTANTS DORM, SHARE, P1, D1, FAIL, STICKY, RESTARTLOSS, OVER, LAG, FORK, BAR, EXITEARLY, XPULL, REPOSTFAIL, REGTIMEOUT, REGERROWED, HOLD, LANDMAX, REGCAS, WAITEXP, INITSHAPE, EXITBOUND, ADMIN, M1, FENCE, REGFENCE, EXITCHK, RECHECK, NRWAKE, NRBUMP
\* DORM: dormant rename/unpin/share writer (no resident actor on this machine)
\*   "carry" R-8.1a fix 8b949531: metadata_with_remote_latch (remote/latch_carry.rs:27-54) GETs and posts the remote
\*           latch verbatim, omitted if absent, Err (skip write) on read failure; atomic here (no interleaving)
\*   "race"  the same carry with the GET and the POST as two steps: the cross-machine TOCTOU (latch_carry.rs:6-7),
\*           the known residual; V pin, not gated
\*   "disk"  mutant, pre-8b949531: posts ExportedMetadata::from_summary(stale disk) (session_admin.rs at 6f54f353)
ASSUME DORM \in {"carry", "race", "disk"}
\* SHARE: share of a RESIDENT writeback session
\*   actor path (all values but "disk"): PersistenceMsg::ShareToBackend (persistence.rs:2754-2764) -> RemoteSync::share ->
\*           SyncMsg::Share (sync.rs:361-387): one upsert+save with the task-owned (live) metadata, in the FIFO
\*   "routed"       ruling R-lrs-r1 (TARGET, EL changing code now): when the actor channel fails or there is no sync, a
\*                  resident writeback session takes the dormant path through latch_carry (remote latch verbatim, or
\*                  skip + error); never a raw disk post
\*   "fallbackDisk" mutant = 726a9b94: on that failure share_through_resident_sync returns Ok(None) (share.rs:145-158)
\*                  and share.rs:113-124 posts ExportedMetadata::from_summary(disk); a failing actor may not have
\*                  applied its last latch, so disk may hold the previous value
\*   "disk"         mutant, pre-c2a7d066: the actor's post plus a direct disk share that lands last
\*   "routedRace"   (N5, residual pin LRS_res_localFallbackRace) the routed fallback's latch_carry GET and POST as two steps in
\*                  one process: the channel closed while the sync task still drains, so its last latch POST can fall between
\*                  the GET and the POST, which writes back the older remote value (same TOCTOU as DORM "race")
ASSUME SHARE \in {"routed", "routedRace", "fallbackDisk", "disk"}
\* EXITBOUND (S3 / R-lrs-f1d, 88ab361e): the FIFO-close wait is a tokio timeout EXIT_WAIT = 80s (fork_barrier.rs:22-39) around the whole
\*   registration future (incl. auth_header_map, client.rs:511) in reupsert_when_registration_finishes (sync.rs:212-234, called :278);
\*   on expiry: warn and exit, no re-upsert (sync.rs:227-231). Nondeterministic here (any time while pending), so 80s vs 30s does not matter:
\*   SyncExit may also fire while the registration PUT is still in flight (reg "pending"), with no re-post; the PUT can land later
\* ADMIN (S2): resident rename/unpin. "off" = not modeled (the share/fork cfgs); "none" = 86e281ba (historical: a closed channel posted
\*   nothing); "routed" = code at 33ea6267 (dadfd09f): the actor path when the actor took the message (actor_took_it,
\*   session_admin.rs:143-153 rename, :261-268 unpin), else the dormant write through latch_carry, and an unreadable remote
\*   latch errors with no write (:177-213 rename, :283-321 unpin); "disk" = mutant: the fallback posts the disk summary
ASSUME EXITBOUND \in BOOLEAN /\ ADMIN \in {"off", "none", "routed", "disk"}
\* M1 (anchored at 6a0a2fa4; was out of scope in v8): reattach on the same process. session/load builds a new actor (its
\*   RemoteSync seeded from the disk summary), then put_resident_for_attach displaces the old resident (agent_ops.rs:5112-5135) and
\*   only kills its process scope (:5150-5157). The displaced handle is dropped, the old persistence actor leaves its loop and runs
\*   its exit flush_pending (persistence.rs:2943) -> sync.flush (:2261-2263) -> the OLD sync_task's SyncMsg::Flush (sync.rs:301-304)
\*   -> do_flush (:161-199): save_session_data(Some(metadata)) (:176-178) and upsert_session(metadata) (:185-187), both with the old
\*   task-owned latch. do_flush is a no-op when nothing is pending (:167-169), so the stale post is possible, not certain. Under replace
\*   it can land after the new actor's posts. sup = the superseded task's pending body ("none" = nothing owed).
\*   "off"  not modeled (every pre-M1 cfg; sup stays "none", state counts unchanged)
\*   "send" code at 8e52a916: the superseded flush posts its stale metadata (the former residual pin LRS_res_m1StaleFlush, retired
\*          at 6a0a2fa4; its config is the mutant LRS_mut_m1SendValue = the fix not applied to a superseded flush)
\*   "omit" code at 6a0a2fa4: a superseded flush omits the metadata key; the backend keeps the stored metadata (HL's probe report)
\*   "null" a superseded flush sends metadata: null; the backend wipes the stored metadata (= no latch, "N"). Mutant
\*          LRS_mut_m1SendNull, and the exploratory null-wipe variant LRS_m1NullWipe
\*   "fenced" (r6, 8db470f2) the fix as coded: a superseded task's drained messages omit the metadata key only while FENCE says superseded
\*          (sync.rs `superseded()` = persistence.rs:4244-4255 `legacy_sync_superseded`); otherwise the task posts as "send" does. Adds
\*          `NewerExits` and, in a fork child, the late-registration re-upsert kind `SupRepost`
\* FENCE (M1 = "fenced"): "live" = the code at 8db470f2: superseded iff the newest registry entry's generation is higher; the entry is removed when the
\*   newer actor ends (persistence.rs:4220-4234 Drop; absent reads false, :4254), so the fence flips back; mutant LRS_mut_m1FenceLive.
\*   "high" = the code at 6a0a2fa4: a never-removed per-session high-water generation (persistence.rs:4215-4263): once superseded, always superseded
\* REGFENCE (M1 = "fenced", fork child): the late fork-registration re-upsert from a superseded task (sync.rs:313-317, :322-323 -> :228-242 @6a0a2fa4; :303-306, :311-312 -> :229-237 @8db470f2)
\*   is fenced like the rest (TRUE: it posts nothing; FALSE = 8db470f2, it upserts the task-owned metadata, unfenced)
\* EXITCHK (M1 = "fenced", fork child, r7 S-m1-6): the FIFO-close path of the sync task checks superseded() BEFORE its bounded wait for the late registration
\*   (sync.rs:322-323 @6a0a2fa4, :318-319 @d06068c4: `reupsert_when_registration_finishes`, which waits up to EXIT_WAIT and
\*   upserts, :244-271). ExitCheck records that the check passed (xb = the frozen task latch); a Reattach in the wait turns it into an owed supR with xp = TRUE.
\* RECHECK (EXITCHK): TRUE = the code at 6a0a2fa4 (sync.rs:262), superseded() is read again after the wait (the PUT is fenced like every other kind); FALSE = d06068c4, only the pre-wait check
\*   (mutant LRS_mut_m1ExitPreCheck)
\* NRWAKE / NRBUMP (M1 = "fenced", r7 R-m1-n4b): a subagent wake registers a persistence actor with no RemoteSync (persistence.rs:3469-3470 @d06068c4,
\*   new_with_explicit_dir, `remote_sync: None`). NRBUMP = TRUE: register_legacy_sync bumps the per-session high-water for it (:4265-4288), so the live
\*   resident actor's sync task reads superseded() from then on and omits metadata from every drained kind (the model: its live Write is suppressed, ghost blk).
\*   FALSE = the code at 6a0a2fa4: only new and load_light (RemoteSync-capable registrations, persistence.rs:3333, :3614) bump; the wake uses register_legacy_sync_without_remote (:3469, :4276-4281)
ASSUME M1 \in {"off", "send", "omit", "null", "fenced"} /\ FENCE \in {"live", "high"} /\ REGFENCE \in BOOLEAN
ASSUME {EXITCHK, RECHECK, NRWAKE, NRBUMP} \subseteq BOOLEAN
\* FORK (F1/F2, C3 ef5b24cc): the modeled session is a fork child whose backend registration (one upsert = PUT
\*   /sessions/{id}, fork.rs:204-238, upsert :231) runs in a spawned task with the COPY-TIME latch cp (fork.rs:126-147,
\*   cp = result.native_form_latch); the body is fixed when sent. BAR:
\*   "wait"     code: fork_barrier::begin before the spawn (fork.rs:121), guard dropped when the task ends (:147, or on
\*              unwind/cancel via Drop, fork_barrier.rs:69-80; the map lock tolerates poison, :44-50, N1); the child's sync_task waits for it before its first
\*              message (sync.rs:243-259, wait fork_barrier.rs:91-102, REGISTRATION_WAIT 5s :20); on expiry it syncs anyway
\*              and re-upserts its live metadata once the late registration finishes (sync.rs:261-273)
\*   "noRepost" mutant: the bounded wait without the late-PUT re-post (plan edit 1 dropped)
\*   "none"     mutant, pre-ef5b24cc: no barrier (the F1/F2 red tests at 6f54f353)
\* EXITEARLY (R-lrs-f1): FALSE = the fix, the child's sync task (or an exit hook) stays alive until the late registration
\*   PUT resolves and then re-upserts if one is owed; it may only end after that. TRUE = the pre-fix shape, today's
\*   pre-fix sync.rs:244 @cd6f3b74 `else { break }`: the task ends on rx close while the registration is still pending, so the
\*   re-upsert never runs (mutant LRS_mut_forkExitEarly).
\* REGTIMEOUT (R-lrs-f1b): the sync task's exit is bounded only by the HTTP client's request timeout on the registration PUT
\*   (no extra exit timer). The PUT then resolves client-side as an error (fork.rs:147 drops the guard, the barrier finishes), the task
\*   may exit once no re-upsert is owed, and the request, already on the wire, can still land server-side later
\*   (reg "timedOut" -> "landed"). FALSE = the unbounded-until-resolved fix (LRS_fork). Residual pin LRS_res_forkRegTimeout.
\* INITSHAPE: restricts the fork child's initial (copy-time latch, live latch) to one shape for per-shape analysis: N0 = (None, F),
\*   N1 = (None, T: derived from the copied Discovery), F0 = (Some(F), F), T1 = (Some(T), T); "any" = all four (every committed cfg).
\* WAITEXP: how the child's own 5s barrier wait (REGISTRATION_WAIT, fork_barrier.rs:20) orders against the registration PUT's client timeout
\*   (30s per request, client.rs:57/:514): "free" = unordered (over-approximation, the gating pin LRS_res_forkRegTimeout); "early" = the code
\*   (5s < 30s): by the time the PUT errors the wait has already expired, so the child syncs "late"; "never" = REGISTRATION_WAIT raised
\*   beyond the client timeout (+ HOLD), so the wait never expires first (the only shape where holding the barrier can matter).
\* Exploratory variants (v8 r5, NOT gating until HL rules on reg-timeout; replace semantics, no conditional write, so a PUT whose
\*   fate is unknown can land at any later time):
\*   REGERROWED (a): when the registration PUT returns an error (client timeout) the guard sets the re-upsert owed, so the child
\*     re-posts its live latch once the guard has dropped (and again at its next flush, which always posts the task-owned metadata)
\*   HOLD (b): after the error the barrier stays held for HOLD more steps (a free time parameter; `Tick` advances it), then releases
\*     as in (a). HOLD = 0 releases at the error. Time is modeled only when HOLD > 0 or LANDMAX < 99.
\*   LANDMAX: the late PUT lands within LANDMAX steps after the client timeout or never (99 = any later time, the replace-semantics
\*     assumption). Safe iff HOLD > LANDMAX, a bound the client does not have today.
\*   REGCAS (hypothetical, EL is checking backend support): the registration PUT is conditional (If-Match on the version it read) and a
\*     late land after the child wrote is rejected.
\* REPOSTFAIL: the late re-upsert fails and only warns (sync.rs:207-209); the owed re-post is consumed with no write and the
\*   child does not mark itself dirty, so the copy-time latch stays until the next flush (residual pin LRS_res_forkRepostFail).
\* XPULL: another machine pulls the child while the registration is still in flight (possible after a late wait: the
\*   child's own upsert created the backend session). fork_barrier's PENDING map is process-local (fork_barrier.rs:41-42),
\*   so the new copy's sync does not wait and the late copy-time PUT replaces its latch (residual pin; same class as M1)
ASSUME FORK \in BOOLEAN /\ BAR \in {"wait", "noRepost", "none"} /\ EXITEARLY \in BOOLEAN /\ XPULL \in BOOLEAN /\ REPOSTFAIL \in BOOLEAN /\ REGTIMEOUT \in BOOLEAN /\ REGERROWED \in BOOLEAN /\ REGCAS \in BOOLEAN
         /\ INITSHAPE \in {"any", "N0", "N1", "F0", "T1"} /\ WAITEXP \in {"free", "early", "never"} /\ HOLD \in 0..2 /\ LANDMAX \in 0..99
\* P1: "raw" fix 8ff127bc: pull keeps a malformed latch raw (pull.rs:157-168), ExportedMetadata re-emits it while the
\*   parsed latch is None (export.rs:119-127, :149-153), apply_native_form_latch clears it (sync.rs:157);
\*   "drop" mutant, pre-8ff127bc: malformed -> None, and the next flush omits the field
ASSUME P1 \in {"raw", "drop"}
\* D1: "fix" 726a9b94: a failed disk write is kept in unp (persistence.rs:2628-2639), retried at the top of
\*   flush_pending (:2246-2247 -> :2098-2106) and overlaid on the loaded summary in upgrade_to_writeback (:2121-2125)
\*   before init_remote_sync; "noRetry" / "noOverlay" mutants drop one half; "none" = pre-726a9b94
ASSUME D1 \in {"fix", "noRetry", "noOverlay", "none"}
\* FAIL: a latch disk write may fail (update_native_form_latch Err). STICKY: the D1 retry may fail too (warn, stays pending,
\*   persistence.rs:2101); without STICKY the retry succeeds (transient fault). unp lives in memory only, so a restart
\*   whose exit flush_pending retry also failed loses it: LocalResume then reads the stale disk. That restart loss is
\*   excluded unless RESTARTLOSS (a residual pin; D1 does not claim to cover it).
\* OVER: a foreign stale-true remote latch may appear (another machine's stale write carried verbatim); probes R-8.1a's
\*   claim that over-latching only costs W_NoForcedInactive
\* LAG: a Pull may observe a remote that misses a latch write still in the sync FIFO (async push, sync.rs); the v7
\*   known residual, excluded from every other cfg (Pull then needs ~dirty)
ASSUME {FAIL, STICKY, RESTARTLOSS, OVER, LAG} \subseteq BOOLEAN

Lat == {"T", "F", "N", "R"}
VARIABLES L, owed, disk, unp, task, rem, wb, dirty, histDisc, dg, escaped, forced, overForced, rawErased, posts,
          reg, cp, syn, repost, tt, held, lastReg, childWrote, sup, supR, nwr, xb, xp, woken, wlive, blk
\* fork: reg = registration "none" | "pending" | "landed"; cp = its copy-time body; syn = child sync_task "wait" (barrier) |
\*   "late" (wait expired) | "run" | "gone"; repost = re-upsert owed after a late registration; ghosts lastReg = the last
\*   backend write was the registration, childWrote = the live sync has written
FV == <<reg, cp, syn, repost, tt, held, sup, supR, nwr, xb, xp, woken>>
\* ghosts: lastReg, childWrote; wlive = a live write landed after a non-remote wake; blk = a live write was suppressed by a wake-bumped fence (r7)
GV == <<lastReg, childWrote, wlive, blk>>
vars == <<L, owed, disk, unp, task, rem, wb, dirty, histDisc, dg, escaped, forced, overForced, rawErased, posts,
          reg, cp, syn, repost, tt, held, lastReg, childWrote, sup, supR, nwr, xb, xp, woken, wlive, blk>>
SyncUp == syn \in {"run", "late"}
Exists == reg \in {"none", "landed"} \/ childWrote          \* the backend session exists (registered, or created by the child's upsert)

B(x) == IF x THEN "T" ELSE "F"
Parsed(v) == v = "T"                       \* only a well-formed Some(d2=true) latches; F, N and R give FALSE
\* a backend write: rawErased if it replaces a raw latch and is not a live-authored well-formed latch
\* r7 n4b: a live write from a task whose fence was bumped by a non-remote registration (NRBUMP /\ woken) omits the metadata: nothing is written, blk is set
LF == NRBUMP /\ woken
Write(v, live) == IF live /\ LF
                   THEN /\ blk' = TRUE /\ UNCHANGED <<rem, rawErased, lastReg, childWrote, wlive>>
                   ELSE /\ rem' = v
                        /\ rawErased' = (rawErased \/ (rem = "R" /\ v # "R" /\ ~(live /\ v \in {"T", "F"})))
                        /\ lastReg' = FALSE /\ childWrote' = (childWrote \/ live)
                        /\ wlive' = (wlive \/ (live /\ woken)) /\ UNCHANGED blk

TypeOK == /\ L \in BOOLEAN /\ owed \in BOOLEAN /\ disk \in Lat /\ unp \in {"none", "T", "F"}
          /\ task \in Lat \cup {"off"} /\ rem \in Lat /\ wb \in BOOLEAN /\ dirty \in BOOLEAN /\ histDisc \in BOOLEAN
          /\ dg \in Lat \cup {"idle"} /\ posts \in 0..2
          /\ reg \in {"none", "pending", "timedOut", "landed"} /\ cp \in Lat /\ syn \in {"wait", "late", "run", "gone"} /\ repost \in BOOLEAN /\ tt \in 0..4 /\ held \in BOOLEAN
          /\ sup \in Lat \cup {"none"} /\ supR \in Lat \cup {"none"} /\ nwr \in BOOLEAN
          /\ xb \in Lat \cup {"none"} /\ xp \in BOOLEAN /\ woken \in BOOLEAN /\ wlive \in BOOLEAN /\ blk \in BOOLEAN

\* a session starts writeback (rem = task, possibly a raw remote under P1) or Local (not on the backend yet)
\* FORK: a fork child, just copied. The copy-time PUT sends the SOURCE session's latch cp (fork.rs:127/:136/:199, result.native_form_latch):
\* N only when the source had none, else Some(F) / Some(T). The child's live latch L may differ: with cp = N the child derives it from the
\* copied Discovery (load_light write-through), so L is TRUE or FALSE; with cp = T / F it is the copied value. Registration pending,
\* no backend session yet. F1 = (cp N, L T), F2 = child clears later; (cp N, L F), (cp F, L F), (cp T, L T) start in agreement.
Init == /\ unp = "none" /\ dg = "idle" /\ sup = "none" /\ supR = "none" /\ nwr = TRUE
        /\ xb = "none" /\ xp = FALSE /\ woken = FALSE /\ wlive = FALSE /\ blk = FALSE
        /\ escaped = FALSE /\ forced = FALSE /\ overForced = FALSE /\ rawErased = FALSE /\ posts = 0
        /\ repost = FALSE /\ lastReg = FALSE /\ childWrote = FALSE /\ tt = 0 /\ held = FALSE
        /\ IF FORK
             THEN /\ cp \in {"N", "F", "T"} /\ L \in BOOLEAN /\ (cp = "T" => L) /\ (cp = "F" => ~L)
                  /\ (INITSHAPE = "any" \/ INITSHAPE = (IF cp = "N" THEN (IF L THEN "N1" ELSE "N0") ELSE IF cp = "F" THEN "F0" ELSE "T1"))
                  /\ owed = L /\ histDisc = L
                  /\ wb = TRUE /\ rem = "N" /\ disk = (IF L THEN "T" ELSE cp) /\ task = disk /\ reg = "pending"
                  \* a derived latch that the copy-time latch does not carry is written through at load_light: a queued upsert, not yet pushed
                  /\ dirty = (Parsed(cp) # L)
                  /\ syn = IF BAR = "none" THEN "run" ELSE "wait"
             ELSE /\ dirty = FALSE /\ L = FALSE /\ owed = FALSE /\ histDisc = FALSE /\ reg = "none" /\ cp = "N" /\ syn = "run"
                  /\ \/ wb = TRUE /\ rem \in {"N", "R"} /\ disk = rem /\ task = rem
                     \/ wb = FALSE /\ rem = "N" /\ disk = "N" /\ task = "off"

\* the latch moves (set: an Inactive request carried Discovery; clear: a compaction left none). The handler
\* writes disk (may fail -> unp, D1) and then tells the sync (persistence.rs:2628-2639).
Persist(v) ==
  /\ IF FAIL /\ D1 # "none"
       THEN \/ disk' = v /\ unp' = "none"
            \/ disk' = disk /\ unp' = v
       ELSE IF FAIL THEN disk' \in {v, disk} /\ unp' = unp ELSE disk' = v /\ unp' = "none"
  /\ task' = IF wb THEN v ELSE task
  /\ dirty' = wb
LatchSet == /\ syn # "gone" /\ xb = "none" /\ ~L /\ L' = TRUE /\ owed' = TRUE /\ histDisc' = TRUE /\ Persist("T")
            /\ UNCHANGED <<rem, wb, dg, escaped, forced, overForced, rawErased, posts>> /\ UNCHANGED FV /\ UNCHANGED GV
Compact == /\ syn # "gone" /\ xb = "none" /\ L /\ L' = FALSE /\ owed' = FALSE /\ histDisc' = FALSE /\ Persist("F")
           /\ UNCHANGED <<rem, wb, dg, escaped, forced, overForced, rawErased, posts>> /\ UNCHANGED FV /\ UNCHANGED GV

\* a primary turn whose selector votes Selected: the latch forces Inactive (switch_projection.rs settle)
Turn == /\ syn # "gone" /\ forced' = L /\ overForced' = (L /\ ~owed) /\ escaped' = (escaped \/ (~L /\ owed))
        /\ UNCHANGED <<L, owed, disk, unp, task, rem, wb, dirty, histDisc, dg, rawErased, posts>> /\ UNCHANGED FV /\ UNCHANGED GV

Retry == IF D1 \in {"fix", "noOverlay"} /\ unp # "none"
           THEN \/ disk' = unp /\ unp' = "none"
                \/ STICKY /\ UNCHANGED <<disk, unp>>
           ELSE UNCHANGED <<disk, unp>>
\* flush_pending: D1 retry first, then the sync posts its task-owned metadata (do_flush)
Flush == /\ Retry
         \* a waiting (barrier) sync_task has not read its FIFO yet; a gone one never will
         /\ IF wb /\ SyncUp THEN Write(task, TRUE) /\ dirty' = FALSE ELSE UNCHANGED <<rem, rawErased, dirty, lastReg, childWrote, wlive, blk>>
         /\ UNCHANGED <<L, owed, task, wb, histDisc, dg, escaped, forced, overForced, posts>> /\ UNCHANGED FV

\* upgrade_to_writeback: flush_pending, load the disk summary, D1 overlay, init_remote_sync, first post
Upgrade == /\ ~wb /\ wb' = TRUE
           /\ \E ok \in IF D1 \in {"fix", "noOverlay"} /\ unp # "none" THEN (IF STICKY THEN BOOLEAN ELSE {TRUE}) ELSE {FALSE} :
              LET d == IF ok THEN unp ELSE disk
                  u == IF ok THEN "none" ELSE unp
                  s == IF D1 \in {"fix", "noRetry"} /\ u # "none" THEN u ELSE d
              IN /\ disk' = d /\ unp' = u
                 /\ task' = s /\ Write(s, TRUE)
           /\ dirty' = FALSE
           /\ UNCHANGED <<L, owed, histDisc, dg, escaped, forced, overForced, posts>> /\ UNCHANGED FV

\* Pull onto a fresh dir (another machine), which becomes the live copy. History rebuilt from updates: no Discovery,
\* so load_light derives nothing. A malformed latch parses to None (pull.rs:157-168); P1 keeps it raw.
\* A Pull of a fork child needs the backend session; the pulled copy gets a fresh sync with no pending registration
\* (the old machine's sync and any re-post it owed: M1; a pending superseded flush (sup, M1 # "off") stays free to land after a Pull).
Pull == /\ wb /\ (LAG \/ ~dirty) /\ Exists /\ (XPULL \/ reg \notin {"pending"}) /\ UNCHANGED <<tt, held, sup, supR, nwr, xp, woken>> /\ xb' = "none" /\ reg' = reg /\ cp' = cp /\ syn' = "run" /\ repost' = FALSE
        /\ L' = Parsed(rem)
        /\ LET kept == IF rem = "R" /\ P1 = "drop" THEN "N" ELSE rem IN disk' = kept /\ task' = kept
        /\ unp' = "none" /\ histDisc' = FALSE /\ dirty' = FALSE
        /\ overForced' = overForced
        /\ UNCHANGED <<owed, rem, wb, dg, escaped, forced, rawErased, posts>> /\ UNCHANGED GV

\* restart on the same machine: the exit flush_pending retried unp (D1); load_light restores Some(saved) or, for
\* None/raw, derives from Discovery and writes a set latch through (persistence.rs load_light, v7). The exit flush is
\* assumed to land (a lost exit flush is the LAG residual)
\* (a restart while a fork registration is pending is not modeled: reg # "pending")
LocalResume ==
  /\ reg \in {"none", "landed"} /\ syn # "gone"
  /\ RESTARTLOSS \/ ~(STICKY /\ D1 \in {"fix", "noOverlay"} /\ unp # "none")
  /\ LET d == IF D1 \in {"fix", "noOverlay"} /\ unp # "none" /\ ~(STICKY /\ RESTARTLOSS) THEN unp ELSE disk
         l == IF d \in {"T", "F"} THEN d = "T" ELSE histDisc
         d2 == IF d \in {"N", "R"} /\ l THEN "T" ELSE d
     IN /\ L' = l /\ disk' = d2 /\ unp' = "none"
        /\ task' = IF wb THEN d2 ELSE "off"
        /\ dirty' = (wb /\ d2 # d)
  \* the old actor's exit flush_pending -> sync.flush posts the task-owned metadata (persistence.rs exit path, v7)
  /\ IF wb THEN Write(task, TRUE) ELSE UNCHANGED <<rem, rawErased, lastReg, childWrote, wlive, blk>>
  /\ UNCHANGED <<owed, wb, histDisc, dg, escaped, forced, overForced, posts>> /\ UNCHANGED FV

\* dormant writer (another machine, or no resident actor here); its disk copy may be stale or absent
Dormant ==
  /\ wb /\ Exists /\ UNCHANGED FV
  /\ \/ DORM = "carry" /\ Write(rem, FALSE) /\ UNCHANGED dg
     \/ DORM = "race" /\ dg = "idle" /\ dg' = rem /\ UNCHANGED <<rem, rawErased>> /\ UNCHANGED GV
     \/ DORM = "race" /\ dg # "idle" /\ Write(dg, FALSE) /\ dg' = "idle"
     \/ DORM = "disk" /\ \E v \in {"N", "F", disk} : Write(v, FALSE) /\ UNCHANGED dg
  /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, escaped, forced, overForced, posts>>

\* share of the resident live session. "disk": the direct post lands after the actor's; its summary may still
\* predate the latch the actor is about to apply (the paused-actor test), i.e. hold the previous value
ShareResident ==
  /\ wb /\ Exists /\ syn # "gone" /\ UNCHANGED FV
  /\ \/ SHARE # "disk" /\ SyncUp /\ Write(task, TRUE) /\ posts' = 1 /\ UNCHANGED dg   \* actor path
     \* actor channel failed / no sync (R-lrs-r1): routed through latch_carry, carry verbatim or skip + error
     \/ SHARE = "routed" /\ Write(rem, FALSE) /\ posts' = 1 /\ UNCHANGED dg
     \/ SHARE \in {"routed", "routedRace"} /\ posts' = 0 /\ UNCHANGED <<rem, rawErased, dg>> /\ UNCHANGED GV
     \* N5: the same carry, GET then POST, with the draining sync task free to post in between
     \/ SHARE = "routedRace" /\ dg = "idle" /\ dg' = rem /\ posts' = posts /\ UNCHANGED <<rem, rawErased>> /\ UNCHANGED GV
     \/ SHARE = "routedRace" /\ dg # "idle" /\ Write(dg, FALSE) /\ dg' = "idle" /\ posts' = 1
     \* 726a9b94: the same failure falls back to the direct disk share
     \/ SHARE = "fallbackDisk" /\ \E v \in {disk, B(~L)} : Write(v, FALSE) /\ posts' = 1 /\ UNCHANGED dg
     \/ SHARE = "disk" /\ \E v \in {disk, B(~L)} : Write(v, FALSE) /\ posts' = 2 /\ UNCHANGED dg
  /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, escaped, forced, overForced>>

\* S2: resident rename/unpin (ADMIN # "off"). Actor path: the title change goes through the FIFO and the sync posts its
\* task-owned (live) metadata. Closed channel: "none" posts nothing, "routed" carries the remote latch (or skips on a
\* failed read), "disk" posts the disk summary (which may predate the latch the actor was about to apply)
ResidentAdmin ==
  /\ ADMIN # "off" /\ wb /\ Exists /\ syn # "gone" /\ UNCHANGED FV
  /\ \/ SyncUp /\ Write(task, TRUE)
     \/ ADMIN = "routed" /\ Write(rem, FALSE)
     \/ ADMIN = "disk" /\ \E v \in {disk, B(~L)} : Write(v, FALSE)
  /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, dg, escaped, forced, overForced, posts>>

\* OVER: a stale-true remote latch the live session did not author (carried verbatim by a dormant writer)
Foreign == /\ OVER /\ wb /\ Exists /\ ~L /\ Write("T", TRUE)   \* a well-formed latch some live session once authored, now stale
           /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, dg, escaped, forced, overForced, posts>> /\ UNCHANGED FV

\* ---- F1/F2 fork barrier ----
FKeep == UNCHANGED <<L, owed, disk, unp, task, wb, histDisc, dg, escaped, forced, overForced, posts, sup, supR, nwr, xb, xp, woken>>
\* REGISTRATION_WAIT expires with the registration still pending (sync.rs:252-258): the child syncs anyway. (HOLD variants assume the
\* second deadline is within REGISTRATION_WAIT; a longer hold is capped by this 5s wait, which would need raising too.)
Timeout == /\ FORK /\ BAR # "none" /\ WAITEXP # "never" /\ syn = "wait" /\ reg = "pending" /\ syn' = "late"
           /\ UNCHANGED <<reg, cp, repost, rem, rawErased, dirty, tt, held>> /\ UNCHANGED GV /\ FKeep
\* the registration PUT lands with its copy-time body (replace semantics) and the guard drops (fork.rs:147): a waiting
\* child is released (Wait::Clear); a late one owes one re-upsert (code: "wait"; dropped by "noRepost"; lost if "gone")
\* (from "timedOut" the PUT lands server-side after the client gave up: the guard already dropped, so nothing is owed.
\* REGCAS: a conditional PUT arriving after the child wrote is rejected, so it writes nothing. LANDMAX: it must land in time.)
RegLand == /\ FORK /\ reg \in {"pending", "timedOut"} /\ reg' = "landed" /\ cp' = cp
           /\ (reg = "pending" \/ tt = 0 \/ tt - 1 <= LANDMAX)
           /\ IF REGCAS /\ childWrote
                THEN UNCHANGED <<rem, rawErased, lastReg>>
                ELSE rem' = cp /\ rawErased' = rawErased /\ lastReg' = TRUE
           /\ childWrote' = childWrote
           /\ syn' = IF reg = "pending" /\ syn = "wait" THEN "run" ELSE syn
           /\ repost' = (reg = "pending" /\ syn = "late" /\ BAR = "wait")
           /\ dirty' = (dirty \/ (reg = "pending" /\ syn = "late" /\ BAR = "wait"))
           /\ UNCHANGED <<tt, held, wlive, blk>> /\ FKeep
\* the effect of the guard dropping (the registration task ending): a waiting child is released; a late one owes one re-upsert;
\* REGERROWED: on a client-side error a re-upsert is owed whenever the sync task is alive
GuardRepost == (syn # "gone") /\ BAR = "wait" /\ (REGERROWED \/ syn = "late")
\* the client-side request timeout fires (R-lrs-f1b): the registration task ends and the guard drops exactly as on a landing, but
\* nothing was written. With HOLD > 0 the guard is held until Release.
RegTimeout == /\ FORK /\ REGTIMEOUT /\ reg = "pending" /\ (WAITEXP # "early" \/ syn # "wait") /\ reg' = "timedOut" /\ cp' = cp
              /\ UNCHANGED <<rem, rawErased, lastReg, childWrote, wlive, blk>>
              /\ tt' = IF HOLD > 0 \/ LANDMAX < 99 THEN 1 ELSE 0
              /\ IF HOLD > 0
                   THEN held' = TRUE /\ UNCHANGED <<syn, repost, dirty>>
                   ELSE /\ held' = FALSE /\ syn' = IF syn = "wait" THEN "run" ELSE syn
                        /\ repost' = GuardRepost /\ dirty' = (dirty \/ GuardRepost)
              /\ FKeep
\* HOLD: the second deadline passes and the held guard drops
Release == /\ held /\ tt - 1 >= HOLD /\ held' = FALSE
           /\ syn' = IF syn = "wait" THEN "run" ELSE syn
           /\ repost' = GuardRepost /\ dirty' = (dirty \/ GuardRepost)
           /\ UNCHANGED <<reg, cp, rem, rawErased, tt>> /\ UNCHANGED GV /\ FKeep
Tick == /\ (HOLD > 0 \/ LANDMAX < 99) /\ tt >= 1 /\ tt < 4 /\ tt' = tt + 1
        /\ UNCHANGED <<reg, cp, syn, repost, held, rem, rawErased, dirty>> /\ UNCHANGED GV /\ FKeep
\* the select arm `finished(done) => None` then upsert of the task-owned metadata (sync.rs:262-273, reupsert_after_late_registration :201-210)
Repost == /\ repost /\ SyncUp
          /\ \/ Write(task, TRUE) /\ repost' = FALSE /\ dirty' = FALSE
             \/ REPOSTFAIL /\ repost' = FALSE /\ dirty' = FALSE /\ UNCHANGED <<rem, rawErased, lastReg, childWrote, wlive, blk>>
          /\ UNCHANGED <<reg, cp, syn, tt, held>> /\ FKeep
\* the child's FIFO closes. EXITEARLY: while the late registration is pending the loop breaks (pre-fix sync.rs:244 @cd6f3b74). Fix (86e281ba; 33ea6267 sync.rs:274-281): the task
\* only ends once the registration landed and no re-upsert is owed (any owed re-post ran first)
SyncExit == /\ FORK /\ ~held /\ syn = "late" /\ syn' = "gone"
            /\ IF EXITEARLY THEN reg = "pending"
               ELSE \/ reg \in (IF REGTIMEOUT THEN {"landed", "timedOut"} ELSE {"landed"}) /\ ~repost
                    \/ EXITBOUND /\ reg = "pending"
            /\ UNCHANGED <<reg, cp, repost, rem, rawErased, dirty, tt, held>> /\ UNCHANGED GV /\ FKeep

\* ---- M1: reattach while the old actor can still post ----
\* the new actor loads the disk summary (load_light: Some(saved) kept, None/raw derived from Discovery and written through) and
\* displaces the old one, whose task-owned latch is the pending exit-flush body if anything is pending. D1 (unp) is excluded.
\* Plain: a resident writeback session. Fork variant (M1 = "fenced", r6): the old task is a late fork child (syn = "late"), the registration
\* has not finished, and the old task may also owe the late-registration re-upsert (supR, sync.rs:303-306 / :311-312); the new actor's own sync
\* stays "late" with its own owed re-post (the existing repost machinery)
Reattach == /\ M1 # "off" /\ wb /\ Exists /\ unp = "none" /\ sup = "none" /\ supR = "none"
            /\ \/ xb = "none" /\ xp' = FALSE /\ syn = "run" /\ reg \in {"none", "landed"} /\ supR' = "none"
               \/ xb = "none" /\ xp' = FALSE /\ M1 = "fenced" /\ FORK /\ syn = "late" /\ reg \in {"pending", "timedOut"} /\ supR' \in {task, "none"}
               \* r7 S-m1-6: the old task's FIFO had closed and its pre-wait superseded() check passed (ExitCheck); it still owes the re-upsert of its frozen metadata
               \/ xb # "none" /\ xp' = TRUE /\ syn \in {"late", "run"} /\ reg \in {"pending", "timedOut", "landed"} /\ supR' = xb
            /\ sup' \in {task, "none"}
            /\ LET l == IF disk \in {"T", "F"} THEN disk = "T" ELSE histDisc
                   d2 == IF disk \in {"N", "R"} /\ l THEN "T" ELSE disk
               IN /\ L' = l /\ disk' = d2 /\ task' = d2 /\ dirty' = (dirty \/ d2 # disk)
            /\ UNCHANGED <<owed, unp, rem, wb, histDisc, dg, escaped, forced, overForced, rawErased, posts>> /\ UNCHANGED <<reg, cp, syn, repost, tt, held, nwr, woken>> /\ xb' = "none" /\ UNCHANGED GV
\* r6: does the fence fire for a superseded task's message now? "high": always; "live": only while the newer actor's registry entry exists
Fenced == FENCE = "high" \/ nwr
\* the superseded actor's exit flush lands (any time after the reattach): "send" its stale latch, "omit" nothing about metadata,
\* "null" a wipe, "fenced" omit if the fence fires else the stale post. It is not the live session's write (live = FALSE)
SupFlush == /\ sup # "none" /\ sup' = "none"
            /\ CASE M1 = "send" -> Write(sup, FALSE)
                 [] M1 = "null" -> Write("N", FALSE)
                 [] M1 = "fenced" /\ ~Fenced -> Write(sup, FALSE)
                 [] OTHER       -> UNCHANGED <<rem, rawErased, lastReg, childWrote, wlive, blk>>
            /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, dg, escaped, forced, overForced, posts>> /\ UNCHANGED <<reg, cp, syn, repost, tt, held, supR, nwr, xb, xp, woken>>
\* r6: the superseded fork child's late-registration re-upsert, once the registration has finished (the barrier is released): REGFENCE = FALSE posts
\* its task-owned metadata (upsert_session, sync.rs:229-237), TRUE is fenced (and then also subject to FENCE)
\* r7 (S-m1-6): xp = the check ran before the wait (ExitCheck) and passed; RECHECK reads the fence again at the PUT, the d06068c4 code (RECHECK = FALSE) does not
SupRepost == /\ M1 = "fenced" /\ supR # "none" /\ reg \in {"landed", "timedOut"} /\ supR' = "none" /\ xp' = FALSE
             /\ IF REGFENCE /\ Fenced /\ (RECHECK \/ ~xp) THEN UNCHANGED <<rem, rawErased, lastReg, childWrote, wlive, blk>> ELSE Write(supR, FALSE)
             /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, dg, escaped, forced, overForced, posts>> /\ UNCHANGED <<reg, cp, syn, repost, tt, held, sup, nwr, xb, woken>>
\* r6: the newer actor ends while a superseded flush is still pending: its registry entry is removed (persistence.rs:4220-4234), and its own exit flush
\* may post the task-owned metadata first. The exit flush_pending retries the D1 latch write first (persistence.rs:2250-2251 @8db470f2, as Flush does),
\* so `Retry` is part of the step; without it the step posted with a failed latch write still owed (a model artifact, fixed in the r6 combined trace)
NewerExits == /\ M1 = "fenced" /\ nwr /\ (sup # "none" \/ supR # "none") /\ nwr' = FALSE
              /\ IF SyncUp /\ wb THEN \/ Write(task, TRUE) /\ dirty' = FALSE
                                    \/ UNCHANGED <<rem, rawErased, lastReg, childWrote, dirty, wlive, blk>>
                 ELSE UNCHANGED <<rem, rawErased, lastReg, childWrote, dirty, wlive, blk>>
              /\ Retry /\ UNCHANGED <<L, owed, task, wb, histDisc, dg, escaped, forced, overForced, posts>> /\ UNCHANGED <<reg, cp, syn, repost, tt, held, sup, supR, xb, xp, woken>>

\* r7 S-m1-6: the late fork child's FIFO has closed and sync.rs:318-319 evaluated superseded() (false: no newer actor yet) before the bounded wait for the registration;
\* the metadata it will upsert afterwards is frozen at the task latch of this moment (the closed FIFO delivers no more messages)
ExitCheck == /\ EXITCHK /\ M1 = "fenced" /\ FORK /\ xb = "none" /\ sup = "none" /\ supR = "none" /\ syn = "late" /\ reg \in {"pending", "timedOut"}
             /\ xb' = task
             /\ UNCHANGED <<L, owed, disk, unp, task, rem, wb, dirty, histDisc, dg, escaped, forced, overForced, rawErased, posts>> /\ UNCHANGED <<reg, cp, syn, repost, tt, held, sup, supR, nwr, xp, woken>> /\ UNCHANGED GV
\* r7 R-m1-n4b: a subagent wake registers a persistence actor with no RemoteSync while the resident one lives (persistence.rs:3469-3470); whether it overlaps a live actor with
\* the same id is the open round-7 question, here it is the premise. NRBUMP decides if it moves the high-water
NRWake == /\ NRWAKE /\ M1 = "fenced" /\ wb /\ ~woken /\ woken' = TRUE
          /\ UNCHANGED <<L, owed, disk, unp, task, rem, wb, dirty, histDisc, dg, escaped, forced, overForced, rawErased, posts>> /\ UNCHANGED <<reg, cp, syn, repost, tt, held, sup, supR, nwr, xb, xp>> /\ UNCHANGED GV

Next == LatchSet \/ Compact \/ Turn \/ Flush \/ Upgrade \/ Pull \/ LocalResume \/ Dormant \/ ShareResident \/ ResidentAdmin \/ Foreign
        \/ Timeout \/ RegLand \/ RegTimeout \/ Release \/ Tick \/ Repost \/ SyncExit \/ Reattach \/ SupFlush \/ SupRepost \/ NewerExits \/ ExitCheck \/ NRWake
Spec == Init /\ [][Next]_vars

\* ---- gating (ruling 8.1 safety, the same property as NativePlayback) ----
LatchHoldsUntilCut == ~escaped
NoSilentLatchLoss == owed => L
\* P1: a raw remote latch is replaced only by a well-formed latch the live session authored
RawKept == ~rawErased
\* R1 exactly-one: a resident share is one metadata-bearing post
SharePostsOnce == posts <= 1
\* F1/F2 barrier: the copy-time registration is never the last backend write after the child's live sync wrote,
\* unless the child's re-upsert is still owed (and then the live value is dirty, i.e. queued to land after it)
ForkPutNotLast == ~(lastReg /\ childWrote /\ ~repost)
\* the guard-free form: the copy-time registration is the last backend write (no childWrote guard, no owed re-post)
FPNL_noGuard == ~(lastReg /\ ~repost)
\* what a Pull would rebuild from the remote is the live latch (the truth), or the correct live value is already queued in the
\* sync FIFO (dirty, the task-owned metadata holds the live latch, the task is alive), so the next write lands it and no Pull
\* can observe the stale remote before that (Pull needs ~dirty)
SoundRemote == Parsed(rem) = L \/ (dirty /\ Parsed(task) = L /\ syn # "gone")
\* (2a) childWrote = FALSE and the copy-time PUT is the last backend write => the remote latch equals the live latch or its equivalent
PutLastUnwrittenSound == (lastReg /\ ~childWrote) => SoundRemote
\* (2a') the same without the queued-write disjunct: V on LRS_fork, which shows that disjunct is needed (a latch set whose first write is still queued)
PutLastUnwrittenExact == (lastReg /\ ~childWrote) => Parsed(rem) = L
\* (2b) every state that violates the unguarded property is a harmless one (child never wrote, remote sound)
FPNL_noGuardOnlyHarmless == (lastReg /\ ~repost) => (~childWrote /\ SoundRemote)
\* ---- witnesses (expected V where reachable) ----
W_NoForcedInactive == ~forced
W_NoOverForced == ~overForced
W_NoRawRemote == rem # "R"
W_NoUpgradeOwingDisk == ~(~wb /\ unp # "none")
W_NoShare == posts = 0
W_NoRaceInFlight == dg = "idle"
W_NoLateRegistration == syn # "late"
W_NoRepost == ~repost
W_NoExit == syn # "gone"
\* witness: childWrote = FALSE and the copy-time PUT is the last backend write is reachable
W_NoSupPending == sup = "none"                   \* M1: a reattach left a superseded flush owed
W_NoNewerExitPending == nwr    \* r6: the newer actor ended with a superseded flush owed
W_NoSupRepostPending == supR = "none"
\* r7: the exit-path check ran and a reattach landed in its wait (xp); a live write was suppressed by a wake-bumped fence (blk); a live write landed after a wake
W_NoExitCheckArmed == xb = "none"
W_NoExitWaitReattach == ~xp
W_NoLivePostAfterWake == ~wlive
LiveNeverFenced == ~blk
W_NoStaleSup == ~(sup # "none" /\ sup # task)    \* M1: ... and its body differs from the live task latch
W_NoPutLastUnwritten == ~(lastReg /\ ~childWrote)
=============================================================================
