---------------------------- MODULE SessionDeleteFence ----------------------------
(* pr80 delete race, successor to the LatchReplaceDel spike. Base 8700b323 (data-only delete) vs b7a94708 (data + row delete) with the
   EL fence proposal 3a (tombstone set + marker checked at send time, guard 1 ACP teardown confirm, guard 2 CLI live-pid refusal).
   One session id, one backend. The latch is abstracted to "metadata present": a full send carries metadata, an omit send does not
   (a superseded actor's M1 shape). Backend creates a row on write (PUT confirmed live, POST per the mock). *)
EXTENDS Naturals, Sequences
CONSTANTS
  ROW,        \* TRUE = #80 (DELETE /data then DELETE /sessions/{id}); FALSE = 8700b323 (data only)
  TS_SET,     \* delete writes the in-process tombstone set (visible only in the deleting process)
  TS_MARK,    \* delete writes the local marker file (visible to every process on this machine)
  G1,         \* guard 1 (ACP path): row delete only if teardown confirmed the stop
  G2,         \* guard 2 (CLI path): refuse when active_sessions lists a live pid
  INFLIGHT,   \* a send checks the fence first and lands later (window); FALSE = check and land are one step
  PROC2,      \* a second local writer process that sees only the marker
  REMOTE,     \* a writer on another machine (environment action, no fence)
  UNTRACKED,  \* the home process is not in active_sessions (untracked headless), so guard 2 does not see it
  TSFIRST,    \* ACP path writes the tombstone before the teardown instead of after
  POSTCREATE, \* POST /data creates a missing row (mock: yes; live: only PUT s0 @661162ea is probed)
  BACKEND_404S_ON_DELETED, \* FALSE = create on write (mock, live s0); TRUE = the backend refuses every write to a deleted id (unprobed)
  BYPASS,     \* a writer outside sync_task: dormant rename/unpin and direct share, live only until the local delete
  BYPASSCHK,  \* the bypass writers also check the tombstone
  REENTRY,    \* a caller can re-enter the id after the delete: session/new with an id, import, fork with a wire id, resume by pull
  MUT,        \* "none" | "tsLate" | "checkEnq" | "fenceKeyed" | "expire" | "g1Ignore" | "noRefNew" | "noRefImport" | "noRefFork" | "noRefPull" | "drain"
              \* fence-3b: "silentAbort" | "retryNotIdem" | "retryEarlyRow" | "silentResume"
  ABORT,      \* fence-3b D1: the delete can abort after the marker (fsync, list_summaries, remote delete, local delete) and be retried
  AUTHRETRY,  \* fence-3b D2: a write can get a 401, await a token refresh, and be resent
  D2FIX,      \* fence-3b D2 ruling: re-check deleted() before the resend
  LOUDPULL    \* fence-3b D3 ruling: a user-facing resume of a tombstoned id fails loudly; a background pull returns silent None
ASSUME {ROW, TS_SET, TS_MARK, G1, G2, INFLIGHT, PROC2, REMOTE, UNTRACKED, TSFIRST, POSTCREATE, BACKEND_404S_ON_DELETED, BYPASS, BYPASSCHK, REENTRY, ABORT, AUTHRETRY, D2FIX, LOUDPULL} \subseteq BOOLEAN
ASSUME MUT \in {"none", "tsLate", "checkEnq", "fenceKeyed", "expire", "g1Ignore", "noRefNew", "noRefImport", "noRefFork", "noRefPull", "drain", "silentAbort", "retryNotIdem", "retryEarlyRow", "silentResume"}

BUD == 2
SK == {"full", "omit", "title", "share"}   \* send kinds of sync_task: full flush, data-only (superseded flush), title-only PUT, share
Kinds == SK \cup {"none"}
VARIABLES row, content, meta, bdel, lateLatch, lateAny, lateOmitRow,
          rowDeleted, fin, st, path, pc, conf, setW, markW, localGone,
          act, homeAlive, q, fl, bw, q2, fl2, bw2, rw, bwB, re, rebirth, silentRe,
          \* fence-3b
          abortPt, delErr, aborts, retries, fenceBreak, rs1, rs2, userSilent, bgSilent
BK  == <<row, content, meta, bdel, lateLatch, lateAny, lateOmitRow>>
DV  == <<rowDeleted, fin, st, path, pc, conf, setW, markW, localGone>>
RV  == <<re, rebirth, silentRe>>
W1V == <<act, homeAlive, q, fl, bw>>
W2V == <<q2, fl2, bw2>>
AV  == <<abortPt, delErr, aborts, retries, fenceBreak>>
RSV == <<rs1, rs2>>
PV  == <<userSilent, bgSilent>>
vars == <<row, content, meta, bdel, lateLatch, lateAny, lateOmitRow, rowDeleted, fin, st, path, pc, conf, setW, markW, localGone,
          act, homeAlive, q, fl, bw, q2, fl2, bw2, rw, bwB, re, rebirth, silentRe,
          abortPt, delErr, aborts, retries, fenceBreak, rs1, rs2, userSilent, bgSilent>>

CORE == IF ROW THEN <<"dd", "dr">> ELSE <<"dd">>
TSS  == (IF TS_SET THEN <<"ts1">> ELSE <<>>) \o (IF TS_MARK THEN <<"ts2">> ELSE <<>>)
LD == <<"ld">>
Ord(p) == IF p = "acp"
            THEN (IF MUT = "tsLate" THEN <<"td">> \o CORE \o LD \o TSS
                  ELSE IF TSFIRST THEN TSS \o <<"td">> \o CORE \o LD ELSE <<"td">> \o TSS \o CORE \o LD)
            ELSE (IF MUT = "tsLate" THEN CORE \o LD \o TSS ELSE TSS \o CORE \o LD)
LastBackend == IF ROW THEN "dr" ELSE "dd"

\* what a writer sees at check time
Vis1 == markW \/ (setW /\ path = "acp")
Vis2 == markW

\* a backend write lands (create on write unless BACKEND_404S_ON_DELETED); ghosts record landings after the delete finished.
\* kinds: full = POST data + PUT with metadata; omit = POST data without metadata (superseded flush); title = PUT title only;
\* share = PUT + POST without metadata; meta = POST metadata only (dormant rename/unpin)
KCreates(k) == k \in {"full", "title", "share"} \/ POSTCREATE
LandB(k) ==
  LET refused == BACKEND_404S_ON_DELETED /\ bdel
      eff == ~refused /\ (row \/ KCreates(k))
      created == eff /\ ~row
  IN /\ row' = (row \/ eff)
     /\ content' = (content \/ (eff /\ k \in {"full", "omit", "share"}))
     /\ meta' = IF eff /\ k \in {"full", "meta"} THEN "latch" ELSE meta
     /\ bdel' = bdel
     /\ lateAny' = (lateAny \/ (fin /\ eff))
     /\ lateLatch' = (lateLatch \/ (fin /\ eff /\ k \in {"full", "meta"}))
     /\ lateOmitRow' = (lateOmitRow \/ (fin /\ created /\ k \in {"omit", "title", "share"}))
     /\ fenceBreak' = (fenceBreak \/ (st = "aborted" /\ eff))

TypeOK == /\ abortPt \in {"none", "fsync", "list", "remote", "local"} /\ delErr \in BOOLEAN /\ aborts \in 0..2 /\ retries \in 0..2
          /\ fenceBreak \in BOOLEAN /\ rs1 \in Kinds /\ rs2 \in Kinds /\ userSilent \in BOOLEAN /\ bgSilent \in BOOLEAN
          /\ /\ row \in BOOLEAN /\ content \in BOOLEAN /\ meta \in {"none", "latch"}
          /\ st \in {"idle", "run", "refused", "aborted", "done"} /\ path \in {"none", "acp", "cli"}
          /\ q \in Kinds /\ fl \in Kinds /\ q2 \in Kinds /\ fl2 \in Kinds /\ bw \in 0..BUD /\ bw2 \in 0..BUD /\ rw \in 0..1 /\ bwB \in 0..1

Init == /\ abortPt = "none" /\ delErr = FALSE /\ aborts = 0 /\ retries = 0 /\ fenceBreak = FALSE /\ rs1 = "none" /\ rs2 = "none" /\ userSilent = FALSE /\ bgSilent = FALSE
        /\ row = TRUE /\ content = TRUE /\ meta = "latch" /\ bdel = FALSE /\ localGone = FALSE /\ bwB = 0 /\ re = FALSE /\ rebirth = FALSE /\ silentRe = FALSE
        /\ lateLatch = FALSE /\ lateAny = FALSE /\ lateOmitRow = FALSE
        /\ rowDeleted = FALSE /\ fin = FALSE /\ st = "idle" /\ path = "none" /\ pc = 0 /\ conf = FALSE /\ setW = FALSE /\ markW = FALSE
        /\ act = "live" /\ homeAlive = TRUE /\ q = "none" /\ fl = "none" /\ bw = 0
        /\ q2 = "none" /\ fl2 = "none" /\ bw2 = 0 /\ rw = 0

\* ---- the delete ----
Start == /\ st = "idle"
         /\ \E p \in {"acp", "cli"} :
              IF p = "cli" /\ G2 /\ homeAlive /\ ~UNTRACKED
                THEN st' = "refused" /\ UNCHANGED <<path, pc>> /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
                ELSE st' = "run" /\ path' = p /\ pc' = 1
         /\ UNCHANGED <<rowDeleted, fin, conf, setW, markW, localGone>> /\ UNCHANGED BK /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV

\* the step the delete is on
Cur == Ord(path)[pc]
Advance == /\ pc' = pc + 1 /\ st' = IF pc = Len(Ord(path)) THEN "done" ELSE "run"

\* ACP teardown: hard stop of the resident actor (exit flush fire-and-forget: persistence.rs:2947 -> :2265-2266 sync.flush()); the bounded
\* wait may expire (conf FALSE). conf TRUE does not wait for the sync task (the flush stays queued or in flight).
StepTd == /\ st = "run" /\ Cur = "td"
          /\ conf' \in BOOLEAN
          /\ IF act = "live" /\ homeAlive
               THEN act' = "exited" /\ q' \in (IF q = "none" THEN Kinds ELSE {q})
               ELSE UNCHANGED <<act, q>> /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
          /\ Advance /\ UNCHANGED <<rowDeleted, fin, path, setW, markW, localGone>> /\ UNCHANGED BK /\ UNCHANGED <<homeAlive, fl, bw>> /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
StepTs1 == /\ st = "run" /\ Cur = "ts1" /\ setW' = TRUE /\ Advance
           /\ UNCHANGED <<rowDeleted, fin, path, conf, markW, localGone>> /\ UNCHANGED BK /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
StepTs2 == /\ st = "run" /\ Cur = "ts2" /\ markW' = TRUE
           /\ IF ABORT /\ aborts < 2
                THEN \/ Advance /\ UNCHANGED <<st, abortPt, delErr, aborts>>
                     \/ /\ st' = "aborted" /\ abortPt' = "fsync" /\ delErr' = (MUT # "silentAbort") /\ aborts' = aborts + 1 /\ UNCHANGED pc
                ELSE Advance /\ UNCHANGED <<abortPt, delErr, aborts>>
           /\ UNCHANGED <<rowDeleted, fin, path, conf, setW, localGone>> /\ UNCHANGED BK /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED <<retries, fenceBreak>> /\ UNCHANGED RSV /\ UNCHANGED PV
\* candidate "drain" (beyond 3a): delete data waits until the home process has no request on the wire (join the sync task after the tombstone)
StepDd == /\ st = "run" /\ Cur = "dd" /\ (IF MUT = "drain" THEN fl = "none" ELSE TRUE)
          /\ content' = FALSE /\ fin' = (LastBackend = "dd")
          /\ Advance /\ UNCHANGED <<row, meta, bdel, lateLatch, lateAny, lateOmitRow>> /\ UNCHANGED <<rowDeleted, path, conf, setW, markW, localGone>> /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
SkipRow == G1 /\ path = "acp" /\ ~conf /\ MUT # "g1Ignore"
StepDr == /\ st = "run" /\ Cur = "dr"
          /\ IF SkipRow
               THEN UNCHANGED <<row, content, meta, bdel, rowDeleted>> /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
               ELSE row' = FALSE /\ content' = FALSE /\ meta' = "none" /\ bdel' = TRUE /\ rowDeleted' = TRUE
          /\ fin' = TRUE
          /\ Advance /\ UNCHANGED <<lateLatch, lateAny, lateOmitRow>> /\ UNCHANGED <<path, conf, setW, markW, localGone>> /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
\* the local session dir is removed (after the remote calls, persistence.rs:3752 then the local delete): dormant writers need it, so they stop here
StepLd == /\ st = "run" /\ Cur = "ld" /\ localGone' = TRUE /\ Advance
          /\ UNCHANGED <<rowDeleted, fin, path, conf, setW, markW>> /\ UNCHANGED BK /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV

\* ---- home writer: the resident actor's sync task (same process as an ACP delete, another process for the CLI) ----
\* the check is a deleted() predicate evaluated in every send arm of sync_task, independent of the generation fence.
\* mutant fenceKeyed: the check rides on superseded(), which only strips metadata (full becomes omit) and still sends every arm.
Strip(k) == IF k = "full" THEN "omit" ELSE k
Enq1 == /\ act = "live" /\ homeAlive /\ q = "none" /\ bw < BUD /\ bw' = bw + 1
        /\ \E k \in SK : IF MUT = "checkEnq" /\ Vis1 THEN UNCHANGED q ELSE q' = k /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
        /\ UNCHANGED <<act, homeAlive, fl>> /\ UNCHANGED BK /\ UNCHANGED DV /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
ActExit1 == /\ act = "live" /\ homeAlive /\ act' = "exited"
            /\ q' \in (IF q = "none" THEN Kinds ELSE {q})
            /\ UNCHANGED <<homeAlive, fl, bw>> /\ UNCHANGED BK /\ UNCHANGED DV /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
Send1 == /\ q # "none" /\ homeAlive /\ fl = "none" /\ q' = "none"
         /\ LET k == IF MUT = "fenceKeyed" /\ Vis1 THEN Strip(q) ELSE q
            IN IF Vis1 /\ MUT \notin {"checkEnq", "fenceKeyed"}
                 THEN UNCHANGED BK /\ UNCHANGED fenceBreak /\ UNCHANGED fl /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
                 ELSE IF INFLIGHT THEN fl' = k /\ UNCHANGED BK ELSE LandB(k) /\ UNCHANGED fl /\ UNCHANGED <<abortPt, delErr, aborts, retries>> /\ UNCHANGED RSV /\ UNCHANGED PV
         /\ UNCHANGED <<act, homeAlive, bw>> /\ UNCHANGED DV /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
Land1 == /\ fl # "none" /\ LandB(fl) /\ fl' = "none"
         /\ UNCHANGED <<act, homeAlive, q, bw>> /\ UNCHANGED DV /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED <<abortPt, delErr, aborts, retries>> /\ UNCHANGED RSV /\ UNCHANGED PV
\* the process exits: queued sends die, a request already on the wire still lands
HomeExit == /\ homeAlive /\ ~(path = "acp" /\ st = "run")
            /\ homeAlive' = FALSE /\ act' = "exited" /\ q' = "none" /\ UNCHANGED <<fl, bw>> /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
            /\ UNCHANGED BK /\ UNCHANGED DV /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV

\* ---- second local process: sees only the marker ----
Enq2 == /\ PROC2 /\ q2 = "none" /\ bw2 < BUD /\ bw2' = bw2 + 1
        /\ \E k \in SK : IF MUT = "checkEnq" /\ Vis2 THEN UNCHANGED q2 ELSE q2' = k /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
        /\ UNCHANGED fl2 /\ UNCHANGED BK /\ UNCHANGED DV /\ UNCHANGED W1V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
Send2 == /\ PROC2 /\ q2 # "none" /\ fl2 = "none" /\ q2' = "none"
         /\ LET k == IF MUT = "fenceKeyed" /\ Vis2 THEN Strip(q2) ELSE q2
            IN IF Vis2 /\ MUT \notin {"checkEnq", "fenceKeyed"}
                 THEN UNCHANGED BK /\ UNCHANGED fenceBreak /\ UNCHANGED fl2 /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
                 ELSE IF INFLIGHT THEN fl2' = k /\ UNCHANGED BK ELSE LandB(k) /\ UNCHANGED fl2 /\ UNCHANGED <<abortPt, delErr, aborts, retries>> /\ UNCHANGED RSV /\ UNCHANGED PV
         /\ UNCHANGED bw2 /\ UNCHANGED DV /\ UNCHANGED W1V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV
Land2 == /\ PROC2 /\ fl2 # "none" /\ LandB(fl2) /\ fl2' = "none"
         /\ UNCHANGED <<q2, bw2>> /\ UNCHANGED DV /\ UNCHANGED W1V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED <<abortPt, delErr, aborts, retries>> /\ UNCHANGED RSV /\ UNCHANGED PV

\* ---- another machine: no local fence applies ----
RemoteW == /\ REMOTE /\ rw < 1 /\ rw' = rw + 1
           /\ \E k \in SK : LandB(k)
           /\ UNCHANGED DV /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<bwB>> /\ UNCHANGED RV /\ UNCHANGED <<abortPt, delErr, aborts, retries>> /\ UNCHANGED RSV /\ UNCHANGED PV

\* ---- writers outside sync_task (grouped): dormant rename/unpin (session_admin.rs:201, :306: POST metadata, no messages) and direct share
\* (share.rs:142/145/197), one request in total. They need the local summary, so only until the local delete (StepLd). latch_carry.rs:35 proceeds
\* on a 404. Not modeled separately: fork registration (fork.rs:231, only with a wire id: covered by reentry fork) and pull hydrate (reentry pull).
Bypass == /\ BYPASS /\ ~localGone /\ bwB = 0 /\ bwB' = 1
          /\ \E k \in {"meta", "share"} : IF BYPASSCHK /\ Vis1 THEN UNCHANGED BK /\ UNCHANGED fenceBreak ELSE LandB(k) /\ UNCHANGED <<abortPt, delErr, aborts, retries>> /\ UNCHANGED RSV /\ UNCHANGED PV
          /\ UNCHANGED DV /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED rw /\ UNCHANGED RV /\ UNCHANGED <<abortPt, delErr, aborts, retries>> /\ UNCHANGED RSV /\ UNCHANGED PV

\* ---- id reentry after a completed delete (once): session/new with a caller id (session_setup.rs:416-471), import (session_state.rs:78-111),
\* fork with a wire id (session_admin.rs:948-957 -> fork.rs:75-78), resume by pull when the backend row exists (persistence.rs:3160).
\* Model ruling: each refuses a tombstoned id (loud). A path that does not refuse (mutant) is accepted silently; the writer is then not built
\* (init_remote_sync refuses for a tombstoned id) but the id is reborn. Without a visible tombstone the entry builds a live writer again.
NoRef(rp) == CASE rp = "new" -> "noRefNew" [] rp = "import" -> "noRefImport" [] rp = "fork" -> "noRefFork" [] OTHER -> "noRefPull"
ReentryOK == st = "done" \/ (st = "aborted" /\ abortPt = "local")   \* pull needs no local dir: only after the local delete
Reentry == /\ REENTRY /\ ~re /\ ReentryOK
           /\ \E rp \in {"new", "import", "fork", "pull", "pullUser", "pullBg"} :
                /\ (IF LOUDPULL THEN rp \in {"new", "import", "fork", "pullUser", "pullBg"} ELSE rp \in {"new", "import", "fork", "pull"})
                /\ (rp \notin {"pull", "pullUser", "pullBg"} \/ row \/ (LOUDPULL /\ Vis1))   \* D3: a tombstoned id is refused by the pull guard even when the row is gone
                /\ \/ /\ rp = "pullBg" /\ LOUDPULL                       \* background pull: silent None, no rebirth
                      /\ re' = TRUE /\ UNCHANGED <<rebirth, silentRe>> /\ UNCHANGED <<act, homeAlive, bw>>
                      /\ bgSilent' = (bgSilent \/ Vis1) /\ UNCHANGED userSilent
                   \/ /\ rp = "pullUser" /\ LOUDPULL
                      /\ IF Vis1 /\ MUT # "silentResume"
                           THEN /\ re' = TRUE /\ UNCHANGED <<rebirth, silentRe, act, homeAlive, bw>> /\ UNCHANGED <<userSilent, bgSilent>>   \* loud failure
                           ELSE /\ ~(Vis1 /\ MUT # "silentResume")
                                /\ re' = TRUE /\ rebirth' = TRUE /\ silentRe' = (silentRe \/ Vis1)
                                /\ userSilent' = (userSilent \/ (Vis1 /\ MUT = "silentResume")) /\ UNCHANGED bgSilent
                                /\ IF Vis1 THEN UNCHANGED <<act, homeAlive, bw>> ELSE act' = "live" /\ homeAlive' = TRUE /\ bw' = 0
                   \/ /\ rp \notin {"pullUser", "pullBg"}
                      /\ ~(Vis1 /\ MUT # NoRef(rp))
                      /\ re' = TRUE /\ rebirth' = TRUE /\ silentRe' = (silentRe \/ Vis1)
                      /\ UNCHANGED <<userSilent, bgSilent>>
                      /\ IF Vis1 THEN UNCHANGED <<act, homeAlive, bw>> ELSE act' = "live" /\ homeAlive' = TRUE /\ bw' = 0
           /\ UNCHANGED <<q, fl>> /\ UNCHANGED BK /\ UNCHANGED DV /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED AV /\ UNCHANGED RSV

\* ---- fence-3b D1: the delete aborts after the marker (fail closed: the id stays tombstoned) and can be retried ----
\* abort points: list_summaries (before any remote call), the remote delete (dd or dr fails), the local delete.
\* The fsync point is inside StepTs2. Aborting is loud (delErr) unless MUT = silentAbort.
AbortBeforeDd == /\ ABORT /\ st = "run" /\ Cur = "dd" /\ markW /\ aborts < 2
                 /\ st' = "aborted" /\ abortPt' = "list" /\ delErr' = (MUT # "silentAbort") /\ aborts' = aborts + 1
                 /\ UNCHANGED <<rowDeleted, fin, path, pc, conf, setW, markW, localGone, retries, fenceBreak>> /\ UNCHANGED BK /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED RSV /\ UNCHANGED PV
AbortRemote == /\ ABORT /\ st = "run" /\ Cur \in {"dd", "dr"} /\ markW /\ aborts < 2
               /\ IF Cur = "dd"
                    THEN content' = FALSE /\ UNCHANGED <<row, meta, bdel, rowDeleted>>
                    ELSE IF SkipRow
                           THEN UNCHANGED <<row, content, meta, bdel, rowDeleted>>
                           ELSE row' = FALSE /\ content' = FALSE /\ meta' = "none" /\ bdel' = TRUE /\ rowDeleted' = TRUE
               /\ st' = "aborted" /\ abortPt' = "remote" /\ delErr' = (MUT # "silentAbort") /\ aborts' = aborts + 1
               /\ UNCHANGED <<lateLatch, lateAny, lateOmitRow>> /\ UNCHANGED <<fin, path, pc, conf, setW, markW, localGone, retries, fenceBreak>> /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED RSV /\ UNCHANGED PV
AbortLocal == /\ ABORT /\ st = "run" /\ Cur = "ld" /\ markW /\ aborts < 2
              /\ st' = "aborted" /\ abortPt' = "local" /\ delErr' = (MUT # "silentAbort") /\ aborts' = aborts + 1
              /\ UNCHANGED <<rowDeleted, fin, path, pc, conf, setW, markW, localGone, retries, fenceBreak>> /\ UNCHANGED BK /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED RSV /\ UNCHANGED PV
\* the retry re-runs delete_session_history from the top: mark_deleted again (idempotent: the marker exists), then remote deletes (404 = ok),
\* then the local delete. Idempotent: on a completed delete it changes nothing.
\* mutants: retryNotIdem = a retry of a completed delete removes the marker; retryEarlyRow = the retry removes the marker when it starts.
RetryDel == /\ ABORT /\ st \in {"aborted", "done"} /\ retries < 2 /\ retries' = retries + 1
            /\ IF st = "done"
                 THEN /\ UNCHANGED <<st, pc, localGone, rowDeleted, fin>>
                      /\ IF MUT = "retryNotIdem" THEN markW' = FALSE /\ setW' = FALSE ELSE UNCHANGED <<markW, setW>>
                      /\ UNCHANGED BK
                 ELSE /\ st' = "done" /\ pc' = Len(Ord(path)) + 1 /\ localGone' = TRUE
                      /\ (IF MUT = "retryEarlyRow" THEN markW' = FALSE /\ setW' = FALSE ELSE UNCHANGED <<markW, setW>>)
                      /\ IF abortPt = "local"
                           THEN UNCHANGED <<rowDeleted, fin>> /\ UNCHANGED BK
                           ELSE /\ fin' = TRUE
                                /\ IF ROW /\ ~SkipRow
                                     THEN row' = FALSE /\ content' = FALSE /\ meta' = "none" /\ bdel' = TRUE /\ rowDeleted' = TRUE
                                     ELSE content' = FALSE /\ UNCHANGED <<row, meta, bdel, rowDeleted>>
                                /\ UNCHANGED <<lateLatch, lateAny, lateOmitRow>>
            /\ UNCHANGED <<abortPt, delErr, aborts, fenceBreak>> /\ UNCHANGED <<path, conf>> /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED RSV /\ UNCHANGED PV

\* ---- fence-3b D2: a write passed the check, got a 401, awaits the token refresh (rs), and is resent ----
AuthFail1 == /\ AUTHRETRY /\ q # "none" /\ homeAlive /\ fl = "none" /\ rs1 = "none" /\ q' = "none"
             /\ LET k == IF MUT = "fenceKeyed" /\ Vis1 THEN Strip(q) ELSE q
                IN IF Vis1 /\ MUT \notin {"checkEnq", "fenceKeyed"} THEN UNCHANGED rs1 ELSE rs1' = k
             /\ UNCHANGED <<act, homeAlive, fl, bw>> /\ UNCHANGED BK /\ UNCHANGED DV /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB, rs2>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED PV
Resend1 == /\ AUTHRETRY /\ rs1 # "none" /\ rs1' = "none"
           /\ IF D2FIX /\ Vis1 /\ MUT \notin {"checkEnq", "fenceKeyed"}
                THEN UNCHANGED BK /\ UNCHANGED fl /\ UNCHANGED AV
                ELSE IF INFLIGHT THEN fl' = rs1 /\ UNCHANGED BK /\ UNCHANGED AV ELSE LandB(rs1) /\ UNCHANGED fl /\ UNCHANGED <<abortPt, delErr, aborts, retries>>
           /\ UNCHANGED <<act, homeAlive, q, bw>> /\ UNCHANGED DV /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB, rs2>> /\ UNCHANGED RV /\ UNCHANGED PV
AuthFail2 == /\ AUTHRETRY /\ PROC2 /\ q2 # "none" /\ fl2 = "none" /\ rs2 = "none" /\ q2' = "none"
             /\ LET k == IF MUT = "fenceKeyed" /\ Vis2 THEN Strip(q2) ELSE q2
                IN IF Vis2 /\ MUT \notin {"checkEnq", "fenceKeyed"} THEN UNCHANGED rs2 ELSE rs2' = k
             /\ UNCHANGED <<fl2, bw2>> /\ UNCHANGED BK /\ UNCHANGED DV /\ UNCHANGED W1V /\ UNCHANGED <<rw, bwB, rs1>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED PV
Resend2 == /\ AUTHRETRY /\ PROC2 /\ rs2 # "none" /\ rs2' = "none"
           /\ IF D2FIX /\ Vis2 /\ MUT \notin {"checkEnq", "fenceKeyed"}
                THEN UNCHANGED BK /\ UNCHANGED fl2 /\ UNCHANGED AV
                ELSE IF INFLIGHT THEN fl2' = rs2 /\ UNCHANGED BK /\ UNCHANGED AV ELSE LandB(rs2) /\ UNCHANGED fl2 /\ UNCHANGED <<abortPt, delErr, aborts, retries>>
           /\ UNCHANGED <<q2, bw2>> /\ UNCHANGED DV /\ UNCHANGED W1V /\ UNCHANGED <<rw, bwB, rs1>> /\ UNCHANGED RV /\ UNCHANGED PV

\* mutant: the tombstone expires once the delete is done
Expire == /\ MUT = "expire" /\ st = "done" /\ (setW \/ markW) /\ setW' = FALSE /\ markW' = FALSE
          /\ UNCHANGED <<rowDeleted, fin, st, path, pc, conf, localGone>> /\ UNCHANGED BK /\ UNCHANGED W1V /\ UNCHANGED W2V /\ UNCHANGED <<rw, bwB>> /\ UNCHANGED RV /\ UNCHANGED AV /\ UNCHANGED RSV /\ UNCHANGED PV

Next == Start \/ StepTd \/ StepTs1 \/ StepTs2 \/ StepDd \/ StepDr \/ StepLd
        \/ AbortBeforeDd \/ AbortRemote \/ AbortLocal \/ RetryDel \/ AuthFail1 \/ Resend1 \/ AuthFail2 \/ Resend2
        \/ Enq1 \/ ActExit1 \/ Send1 \/ Land1 \/ HomeExit \/ Enq2 \/ Send2 \/ Land2 \/ RemoteW \/ Bypass \/ Reentry \/ Expire
Spec == Init /\ [][Next]_vars

\* ---- properties ----
NoLatchResurrect     == ~lateLatch               \* no write carrying the latch lands after the delete finished
AnyPostAfterGone     == ~lateAny                 \* no backend write of any kind lands after the delete finished
W_NoOmitResurr       == ~lateOmitRow             \* witness (V = reachable): a metadata-less write recreated the deleted row
NoContentAfterDelete == fin => ~content          \* messages stay empty once the delete finished
RowStaysGone         == ~(rowDeleted /\ row)     \* the row, once deleted, stays deleted
OrphanFree           == st = "done" => ~row      \* the goal of #80: no row left behind
NoRebirth            == ~rebirth                 \* no entry point accepts the id again after the delete
ReentryLoud          == ~silentRe
\* fence-3b
FencedWhileAborted   == ~fenceBreak                \* no backend write lands while an aborted delete is open (writes dropped, init_remote_sync None)
AbortLoud            == aborts = 0 \/ delErr       \* an aborted delete is reported as an error
RetryCompletes       == retries = 0 \/ st = "done" \* a retry finishes the delete
UserResumeLoud       == ~userSilent                \* D3: a user-facing resume of a tombstoned id fails loudly, never silently               \* an entry that meets a visible tombstone must refuse, not proceed silently
================================================================================
