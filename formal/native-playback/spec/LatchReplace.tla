---------------------------- MODULE LatchReplace ----------------------------
(* pr75 v8 (PROVISIONAL, code 726a9b94, pending EL's dormant-share change):  *)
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

CONSTANTS DORM, SHARE, P1, D1, FAIL, STICKY, RESTARTLOSS, OVER, LAG
\* DORM: dormant rename/unpin/share writer (no resident actor on this machine)
\*   "carry" R-8.1a fix 8b949531: metadata_with_remote_latch (remote/latch_carry.rs:27-54) GETs and posts the remote
\*           latch verbatim, omitted if absent, Err (skip write) on read failure; atomic here (no interleaving)
\*   "race"  the same carry with the GET and the POST as two steps: the cross-machine TOCTOU (latch_carry.rs:6-7),
\*           the known residual; V pin, not gated
\*   "disk"  mutant, pre-8b949531: posts ExportedMetadata::from_summary(stale disk) (session_admin.rs at 6f54f353)
ASSUME DORM \in {"carry", "race", "disk"}
\* SHARE: share of a RESIDENT writeback session
\*   "actor" R1 fix c2a7d066: PersistenceMsg::ShareToBackend (persistence.rs:2754-2762) -> RemoteSync::share ->
\*           SyncMsg::Share (sync.rs:324-345): one upsert+save with the task-owned (live) metadata, in the FIFO
\*   "disk"  mutant, pre-c2a7d066: the actor's post plus a direct client.share_session of the disk summary
\*           (share.rs at 6f54f353), which lands last and may predate the actor applying the latch
ASSUME SHARE \in {"actor", "disk"}
\* P1: "raw" fix 8ff127bc: pull keeps a malformed latch raw (pull.rs:157-168), ExportedMetadata re-emits it while the
\*   parsed latch is None (export.rs:119-127, :149-153), apply_native_form_latch clears it (sync.rs:157);
\*   "drop" mutant, pre-8ff127bc: malformed -> None, and the next flush omits the field
ASSUME P1 \in {"raw", "drop"}
\* D1: "fix" 726a9b94: a failed disk write is kept in unp (persistence.rs:2628-2639), retried at the top of
\*   flush_pending (:2246-2247 -> :2098-2106) and overlaid on the loaded summary in upgrade_to_writeback (:2121-2125)
\*   before init_remote_sync; "noRetry" / "noOverlay" mutants drop one half; "none" = pre-726a9b94
ASSUME D1 \in {"fix", "noRetry", "noOverlay", "none"}
\* FAIL: a latch disk write may fail (update_native_form_latch Err). STICKY: the D1 retry may fail too (warn, stays pending,
\*   persistence.rs:2104); without STICKY the retry succeeds (transient fault). unp lives in memory only, so a restart
\*   whose exit flush_pending retry also failed loses it: LocalResume then reads the stale disk. That restart loss is
\*   excluded unless RESTARTLOSS (a residual pin; D1 does not claim to cover it).
\* OVER: a foreign stale-true remote latch may appear (another machine's stale write carried verbatim); probes R-8.1a's
\*   claim that over-latching only costs W_NoForcedInactive
\* LAG: a Pull may observe a remote that misses a latch write still in the sync FIFO (async push, sync.rs); the v7
\*   known residual, excluded from every other cfg (Pull then needs ~dirty)
ASSUME {FAIL, STICKY, RESTARTLOSS, OVER, LAG} \subseteq BOOLEAN

Lat == {"T", "F", "N", "R"}
VARIABLES L, owed, disk, unp, task, rem, wb, dirty, histDisc, dg, escaped, forced, overForced, rawErased, posts
vars == <<L, owed, disk, unp, task, rem, wb, dirty, histDisc, dg, escaped, forced, overForced, rawErased, posts>>

B(x) == IF x THEN "T" ELSE "F"
Parsed(v) == v = "T"                       \* only a well-formed Some(d2=true) latches; F, N and R give FALSE
\* a backend write: rawErased if it replaces a raw latch and is not a live-authored well-formed latch
Write(v, live) == /\ rem' = v
                  /\ rawErased' = (rawErased \/ (rem = "R" /\ v # "R" /\ ~(live /\ v \in {"T", "F"})))

TypeOK == /\ L \in BOOLEAN /\ owed \in BOOLEAN /\ disk \in Lat /\ unp \in {"none", "T", "F"}
          /\ task \in Lat \cup {"off"} /\ rem \in Lat /\ wb \in BOOLEAN /\ dirty \in BOOLEAN /\ histDisc \in BOOLEAN
          /\ dg \in Lat \cup {"idle"} /\ posts \in 0..2

\* a session starts writeback (rem = task, possibly a raw remote under P1) or Local (not on the backend yet)
Init == /\ L = FALSE /\ owed = FALSE /\ unp = "none" /\ dirty = FALSE /\ histDisc = FALSE /\ dg = "idle"
        /\ escaped = FALSE /\ forced = FALSE /\ overForced = FALSE /\ rawErased = FALSE /\ posts = 0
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
LatchSet == /\ ~L /\ L' = TRUE /\ owed' = TRUE /\ histDisc' = TRUE /\ Persist("T")
            /\ UNCHANGED <<rem, wb, dg, escaped, forced, overForced, rawErased, posts>>
Compact == /\ L /\ L' = FALSE /\ owed' = FALSE /\ histDisc' = FALSE /\ Persist("F")
           /\ UNCHANGED <<rem, wb, dg, escaped, forced, overForced, rawErased, posts>>

\* a primary turn whose selector votes Selected: the latch forces Inactive (switch_projection.rs settle)
Turn == /\ forced' = L /\ overForced' = (L /\ ~owed) /\ escaped' = (escaped \/ (~L /\ owed))
        /\ UNCHANGED <<L, owed, disk, unp, task, rem, wb, dirty, histDisc, dg, rawErased, posts>>

Retry == IF D1 \in {"fix", "noOverlay"} /\ unp # "none"
           THEN \/ disk' = unp /\ unp' = "none"
                \/ STICKY /\ UNCHANGED <<disk, unp>>
           ELSE UNCHANGED <<disk, unp>>
\* flush_pending: D1 retry first, then the sync posts its task-owned metadata (do_flush)
Flush == /\ Retry
         /\ IF wb THEN Write(task, TRUE) /\ dirty' = FALSE ELSE UNCHANGED <<rem, rawErased, dirty>>
         /\ UNCHANGED <<L, owed, task, wb, histDisc, dg, escaped, forced, overForced, posts>>

\* upgrade_to_writeback: flush_pending, load the disk summary, D1 overlay, init_remote_sync, first post
Upgrade == /\ ~wb /\ wb' = TRUE
           /\ \E ok \in IF D1 \in {"fix", "noOverlay"} /\ unp # "none" THEN (IF STICKY THEN BOOLEAN ELSE {TRUE}) ELSE {FALSE} :
              LET d == IF ok THEN unp ELSE disk
                  u == IF ok THEN "none" ELSE unp
                  s == IF D1 \in {"fix", "noRetry"} /\ u # "none" THEN u ELSE d
              IN /\ disk' = d /\ unp' = u
                 /\ task' = s /\ Write(s, TRUE)
           /\ dirty' = FALSE
           /\ UNCHANGED <<L, owed, histDisc, dg, escaped, forced, overForced, posts>>

\* Pull onto a fresh dir (another machine), which becomes the live copy. History rebuilt from updates: no Discovery,
\* so load_light derives nothing. A malformed latch parses to None (pull.rs:157-168); P1 keeps it raw.
Pull == /\ wb /\ (LAG \/ ~dirty)
        /\ L' = Parsed(rem)
        /\ LET kept == IF rem = "R" /\ P1 = "drop" THEN "N" ELSE rem IN disk' = kept /\ task' = kept
        /\ unp' = "none" /\ histDisc' = FALSE /\ dirty' = FALSE
        /\ overForced' = overForced
        /\ UNCHANGED <<owed, rem, wb, dg, escaped, forced, rawErased, posts>>

\* restart on the same machine: the exit flush_pending retried unp (D1); load_light restores Some(saved) or, for
\* None/raw, derives from Discovery and writes a set latch through (persistence.rs load_light, v7). The exit flush is
\* assumed to land (a lost exit flush is the LAG residual)
LocalResume ==
  /\ RESTARTLOSS \/ ~(STICKY /\ D1 \in {"fix", "noOverlay"} /\ unp # "none")
  /\ LET d == IF D1 \in {"fix", "noOverlay"} /\ unp # "none" /\ ~(STICKY /\ RESTARTLOSS) THEN unp ELSE disk
         l == IF d \in {"T", "F"} THEN d = "T" ELSE histDisc
         d2 == IF d \in {"N", "R"} /\ l THEN "T" ELSE d
     IN /\ L' = l /\ disk' = d2 /\ unp' = "none"
        /\ task' = IF wb THEN d2 ELSE "off"
        /\ dirty' = (wb /\ d2 # d)
  \* the old actor's exit flush_pending -> sync.flush posts the task-owned metadata (persistence.rs exit path, v7)
  /\ IF wb THEN Write(task, TRUE) ELSE UNCHANGED <<rem, rawErased>>
  /\ UNCHANGED <<owed, wb, histDisc, dg, escaped, forced, overForced, posts>>

\* dormant writer (another machine, or no resident actor here); its disk copy may be stale or absent
Dormant ==
  /\ wb
  /\ \/ DORM = "carry" /\ Write(rem, FALSE) /\ UNCHANGED dg
     \/ DORM = "race" /\ dg = "idle" /\ dg' = rem /\ UNCHANGED <<rem, rawErased>>
     \/ DORM = "race" /\ dg # "idle" /\ Write(dg, FALSE) /\ dg' = "idle"
     \/ DORM = "disk" /\ \E v \in {"N", "F", disk} : Write(v, FALSE) /\ UNCHANGED dg
  /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, escaped, forced, overForced, posts>>

\* share of the resident live session. "disk": the direct post lands after the actor's; its summary may still
\* predate the latch the actor is about to apply (the paused-actor test), i.e. hold the previous value
ShareResident ==
  /\ wb
  /\ \/ SHARE = "actor" /\ Write(task, TRUE) /\ posts' = 1
     \/ SHARE = "disk" /\ \E v \in {disk, B(~L)} : Write(v, FALSE) /\ posts' = 2
  /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, dg, escaped, forced, overForced>>

\* OVER: a stale-true remote latch the live session did not author (carried verbatim by a dormant writer)
Foreign == /\ OVER /\ wb /\ ~L /\ Write("T", TRUE)   \* a well-formed latch some live session once authored, now stale
           /\ UNCHANGED <<L, owed, disk, unp, task, wb, dirty, histDisc, dg, escaped, forced, overForced, posts>>

Next == LatchSet \/ Compact \/ Turn \/ Flush \/ Upgrade \/ Pull \/ LocalResume \/ Dormant \/ ShareResident \/ Foreign
Spec == Init /\ [][Next]_vars

\* ---- gating (ruling 8.1 safety, the same property as NativePlayback) ----
LatchHoldsUntilCut == ~escaped
NoSilentLatchLoss == owed => L
\* P1: a raw remote latch is replaced only by a well-formed latch the live session authored
RawKept == ~rawErased
\* R1 exactly-one: a resident share is one metadata-bearing post
SharePostsOnce == posts <= 1
\* ---- witnesses (expected V where reachable) ----
W_NoForcedInactive == ~forced
W_NoOverForced == ~overForced
W_NoRawRemote == rem # "R"
W_NoUpgradeOwingDisk == ~(~wb /\ unp # "none")
W_NoShare == posts = 0
W_NoRaceInFlight == dg = "idle"
=============================================================================
