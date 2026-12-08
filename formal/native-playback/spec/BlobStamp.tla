------------------------------ MODULE BlobStamp --------------------------------
(* BlobDurable.tla@76321707 MODE "safe", with the "already durable" flag      *)
(* replaced by grok-build#46's stamp table (head b1bac6cc,                    *)
(* crates/codegen/xai-grok-shell/src/session/storage/jsonl/mod.rs):           *)
(*  table   process-global static DURABLE: path -> Stamp (:3554), 1<<16 cap  *)
(*  stamp   unix (dev, ino, size, mtime, mtime_ns, ctime, ctime_ns) (:3560); *)
(*          non-unix (len, modified) only                                    *)
(*  check   is_durable = path symlink_metadata == entry, else drop (:3584)   *)
(*  skip    s3_write_file: addressed && is_durable -> no verify, no fsync    *)
(*          (:3669-3670)                                                     *)
(*  record  existing file: verify read + digest compare, fsync file + dir,  *)
(*          then remember(file.metadata()) = fstat of the synced fd (:3699)  *)
(*          new file: tmp write, fsync, rename, dir fsync, then               *)
(*          remember(symlink_metadata(destination)) = path stat (:3736)      *)
(*  forget  cleanup before remove_file (:4144); delete_session forget_under  *)
(*          (:1853); never on session open (B2)                              *)
(* Being stored in the same module family keeps BlobDurable@76321707 and its *)
(* receipts unchanged; STAMP = "off" here is BlobDurable MODE "resync" plus  *)
(* the verify compare.                                                       *)
(* Abstractions: a stamp is <<ino, t>> (size is equal for any same-digest    *)
(* or same-size rewrite, the worst case; a different size is a fresh t).     *)
(* t is the inode time a modification gets: GRAIN "fine" = every             *)
(* modification gets a new t (APFS ns; Linux multigrain); "coarse" = all     *)
(* modifications inside one clock tick share t (ext4 coarse ktime, HFS+ 1 s, *)
(* NFS). ctime cannot be set by utimes, mtime can: on unix an external       *)
(* writer gets an old t back only through coarse time; non-unix (len, mtime) *)
(* can also restore mtime.                                                   *)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
  STAMP,     \* "off": base 6927f506/58dc9ba7 (verify + fsync every commit, no table)
             \* "path": b1bac6cc (new-file record = path stat after dir fsync, :3736)
             \* "fd": fix, new-file record = fstat of the fd that was synced
             \* "nonunix": b1bac6cc non-unix stamp (len, mtime), no inode
  GRAIN,     \* "fine" | "coarse"
  EXTW,      \* when an outside writer (another process, user, tool) may touch a blob:
             \* "between": between our commits, plus the record race of the new-file path
             \* "closed": only while this process has the session closed (B2 reopen case)
  REOPEN,    \* "keep": b1bac6cc, in-process reopen keeps the table
             \* "forget": session open calls forget_under(dir)
  MUT,       \* "none" | "m_early" (entry recorded before the dir fsync, kept on failure)
             \* | "m_nocheck" (entry trusted without the stat compare)
             \* | "m_noforget" (cleanup deletes without forget)
             \* | "m_persist" (table survives a crash/restart)
  NB, NC, MaxCrash, MaxFail, MaxExt, MaxTick, MaxReopen

B == 1..NB
NONE == <<>>

VARIABLES
  pres, ino, good, dur, tk, clock, nextino,   \* file system
  ent,                                         \* stamp table
  cur, phase, crefs, todo, step, pb, pst, sk,  \* commit in progress (sk: blobs this attempt skipped)
  arefs, acked, badnd, badfg, crashes, fails, exts, ticks, reopens, open, skips, refusals

fsv == <<pres, ino, good, dur, tk, clock, nextino>>
cmv == <<cur, phase, crefs, todo, step, pb, pst, sk>>
ghv == <<arefs, acked, badnd, badfg, crashes, fails, exts, ticks, reopens, open, skips, refusals>>
vars == <<fsv, ent, cmv, ghv>>

Stamp(b) == IF STAMP = "nonunix" THEN <<0, tk[b]>> ELSE <<ino[b], tk[b]>>
\* the time a modification gets now
NowT == IF GRAIN = "fine" THEN clock + 1 ELSE clock
NextClock == IF GRAIN = "fine" THEN clock + 1 ELSE clock

Init ==
  /\ pres = [b \in B |-> FALSE] /\ ino = [b \in B |-> 0] /\ good = [b \in B |-> FALSE]
  /\ dur = [b \in B |-> FALSE] /\ tk = [b \in B |-> 0] /\ clock = 0 /\ nextino = 0
  /\ ent = [b \in B |-> NONE]
  /\ cur = 1 /\ phase = "start" /\ crefs = {} /\ todo = {} /\ step = "idle" /\ pb = 0
  /\ pst = NONE /\ sk = {}
  /\ arefs = {} /\ acked = 0 /\ badnd = FALSE /\ badfg = FALSE
  /\ crashes = 0 /\ fails = 0 /\ exts = 0 /\ ticks = 0 /\ reopens = 0 /\ open = TRUE
  /\ skips = 0 /\ refusals = 0

Begin ==
  /\ phase = "start" /\ open /\ cur <= NC
  /\ \E R \in (SUBSET B) \ {{}}: crefs' = R /\ todo' = R
  /\ phase' = "run" /\ sk' = {}
  /\ UNCHANGED <<fsv, ent, cur, step, pb, pst, ghv>>

\* is_durable (:3584-3595): entry present and equal to the path's stat now
Hit(b) ==
  /\ STAMP # "off" /\ ent[b] # NONE
  /\ (MUT = "m_nocheck" \/ (pres[b] /\ ent[b] = Stamp(b)))

Skip(b) ==
  /\ phase = "run" /\ step = "idle" /\ b \in todo /\ Hit(b)
  /\ todo' = todo \ {b} /\ skips' = skips + 1 /\ sk' = sk \cup {b}
  /\ UNCHANGED <<fsv, ent, cur, phase, crefs, step, pb, pst>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, fails, exts, ticks, reopens, open, refusals>>

\* existing file (:3671-3703): verify read; mismatch -> InvalidData, the commit fails, no ack
VerifyRefuse(b) ==
  /\ phase = "run" /\ step = "idle" /\ b \in todo /\ ~Hit(b) /\ pres[b] /\ ~good[b]
  /\ refusals' = refusals + 1 /\ cur' = cur + 1 /\ phase' = "start" /\ todo' = {} /\ sk' = {}
  /\ ent' = [ent EXCEPT ![b] = NONE]
  /\ UNCHANGED <<fsv, crefs, step, pb, pst>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, fails, exts, ticks, reopens, open, skips>>

\* bytes verified, fsync file + parent dir returned Ok, remember(fstat of that fd)
SyncExisting(b) ==
  /\ phase = "run" /\ step = "idle" /\ b \in todo /\ ~Hit(b) /\ pres[b] /\ good[b]
  /\ dur' = [dur EXCEPT ![b] = TRUE]
  /\ ent' = [ent EXCEPT ![b] = IF STAMP = "off" THEN NONE ELSE Stamp(b)]
  /\ todo' = todo \ {b}
  /\ UNCHANGED <<pres, ino, good, tk, clock, nextino, cur, phase, crefs, step, pb, pst, sk, ghv>>

\* either barrier fails: the commit errors and restarts from the top; no remember
\* (m_early: the entry was taken before the barrier and stays)
SyncExistingFail(b) ==
  /\ phase = "run" /\ step = "idle" /\ b \in todo /\ ~Hit(b) /\ pres[b] /\ good[b]
  /\ fails < MaxFail /\ fails' = fails + 1 /\ todo' = crefs /\ sk' = {}
  /\ ent' = [ent EXCEPT ![b] = IF MUT = "m_early" /\ STAMP # "off" THEN Stamp(b) ELSE NONE]
  /\ UNCHANGED <<fsv, cur, phase, crefs, step, pb, pst>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, exts, ticks, reopens, open, skips, refusals>>

\* a new inode for a path: fresh, or (inode reuse) the path's previous number
NewIno(b) == {nextino + 1} \cup (IF ino[b] > 0 THEN {ino[b]} ELSE {})

\* new file (:3704-3741): tmp write + fsync + rename + dir fsync all Ok, then the record step
WriteNew(b) ==
  /\ phase = "run" /\ step = "idle" /\ b \in todo /\ ~Hit(b) /\ ~pres[b]
  /\ \E i \in NewIno(b):
       /\ ino' = [ino EXCEPT ![b] = i]
       /\ pst' = IF STAMP = "nonunix" THEN <<0, NowT>> ELSE <<i, NowT>>
  /\ nextino' = nextino + 1
  /\ pres' = [pres EXCEPT ![b] = TRUE] /\ good' = [good EXCEPT ![b] = TRUE]
  /\ dur' = [dur EXCEPT ![b] = TRUE] /\ tk' = [tk EXCEPT ![b] = NowT] /\ clock' = NextClock
  /\ step' = (IF STAMP = "off" THEN "idle" ELSE "rec") /\ pb' = b
  /\ todo' = (IF STAMP = "off" THEN todo \ {b} ELSE todo)
  /\ ent' = [ent EXCEPT ![b] = NONE]
  /\ UNCHANGED <<cur, phase, crefs, sk, ghv>>

\* remember: "path" and "nonunix" stat the path now (:3736); "fd" uses the synced fd's stat
Record ==
  /\ step = "rec"
  /\ ent' = [ent EXCEPT ![pb] =
        IF STAMP = "fd" THEN pst ELSE IF pres[pb] THEN Stamp(pb) ELSE NONE]
  /\ todo' = todo \ {pb} /\ step' = "idle" /\ pb' = 0 /\ pst' = NONE
  /\ UNCHANGED <<fsv, cur, phase, crefs, sk, ghv>>

\* new file fails: before the rename (nothing visible) or after it, before the dir fsync
\* returned (renamed, synced data, directory entry not durable)
WriteNewFail(b) ==
  /\ phase = "run" /\ step = "idle" /\ b \in todo /\ ~Hit(b) /\ ~pres[b]
  /\ fails < MaxFail /\ fails' = fails + 1 /\ todo' = crefs /\ sk' = {}
  /\ \/ /\ UNCHANGED <<fsv>> /\ ent' = [ent EXCEPT ![b] = NONE]
     \/ /\ \E i \in NewIno(b):
             /\ ino' = [ino EXCEPT ![b] = i]
             /\ ent' = [ent EXCEPT ![b] =
                   IF MUT = "m_early" /\ STAMP # "off"
                   THEN (IF STAMP = "nonunix" THEN <<0, NowT>> ELSE <<i, NowT>>) ELSE NONE]
        /\ nextino' = nextino + 1
        /\ pres' = [pres EXCEPT ![b] = TRUE] /\ good' = [good EXCEPT ![b] = TRUE]
        /\ dur' = [dur EXCEPT ![b] = FALSE] /\ tk' = [tk EXCEPT ![b] = NowT]
        /\ clock' = NextClock
  /\ UNCHANGED <<cur, phase, crefs, step, pb, pst>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, exts, ticks, reopens, open, skips, refusals>>

\* authority published, then ack; ghosts record what the ack covered
Publish ==
  /\ phase = "run" /\ todo = {} /\ step = "idle"
  /\ badnd' = (badnd \/ \E b \in sk: ~(pres[b] /\ dur[b]))
  /\ badfg' = (badfg \/ \E b \in sk: ~(pres[b] /\ good[b]))
  /\ arefs' = crefs /\ acked' = acked + 1 /\ cur' = cur + 1 /\ phase' = "start"
  /\ UNCHANGED <<fsv, ent, crefs, todo, step, pb, pst, sk>>
  /\ UNCHANGED <<crashes, fails, exts, ticks, reopens, open, skips, refusals>>

\* our cleanup (:4144): forget, then remove_file; only unreferenced blobs
Cleanup(b) ==
  /\ phase = "start" /\ open /\ pres[b] /\ b \notin arefs
  /\ pres' = [pres EXCEPT ![b] = FALSE] /\ dur' = [dur EXCEPT ![b] = FALSE]
  /\ good' = [good EXCEPT ![b] = FALSE]
  /\ ent' = IF MUT = "m_noforget" THEN ent ELSE [ent EXCEPT ![b] = NONE]
  /\ UNCHANGED <<ino, tk, clock, nextino, cmv, ghv>>

\* coarse clock moves to the next tick
Tick ==
  /\ GRAIN = "coarse" /\ ticks < MaxTick
  /\ clock' = clock + 1 /\ ticks' = ticks + 1
  /\ UNCHANGED <<pres, ino, good, dur, tk, nextino, ent, cmv>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, fails, exts, reopens, open, skips, refusals>>

\* in-process close / reopen of the session (same store static)
Close ==
  /\ open /\ phase = "start" /\ reopens < MaxReopen
  /\ open' = FALSE
  /\ UNCHANGED <<fsv, ent, cmv, arefs, acked, badnd, badfg, crashes, fails, exts, ticks, reopens, skips, refusals>>
Reopen ==
  /\ ~open /\ open' = TRUE /\ reopens' = reopens + 1
  /\ ent' = IF REOPEN = "forget" THEN [b \in B |-> NONE] ELSE ent
  /\ UNCHANGED <<fsv, cmv, arefs, acked, badnd, badfg, crashes, fails, exts, ticks, skips, refusals>>

ExtOK(b) ==
  /\ exts < MaxExt
  /\ \/ EXTW = "closed" /\ ~open
     \/ EXTW = "between" /\ (phase = "start" \/ (step = "rec" /\ b = pb))

\* t an outside modification gets: now; non-unix may also restore the old mtime (utimes)
ExtT(b) == IF STAMP = "nonunix" THEN {NowT, tk[b]} ELSE {NowT}

\* same-size in-place rewrite (truncate + write), same bytes or not, not fsynced
ExtRewrite(b) ==
  /\ ExtOK(b) /\ pres[b]
  /\ \E g \in BOOLEAN, t \in ExtT(b):
       good' = [good EXCEPT ![b] = g] /\ tk' = [tk EXCEPT ![b] = t]
  /\ dur' = [dur EXCEPT ![b] = FALSE] /\ clock' = NextClock /\ exts' = exts + 1
  /\ UNCHANGED <<pres, ino, nextino, ent, cmv>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, fails, ticks, reopens, open, skips, refusals>>

\* replace by rename over the path (new inode), not fsynced
ExtReplace(b) ==
  /\ ExtOK(b) /\ pres[b]
  /\ \E g \in BOOLEAN, t \in ExtT(b):
       good' = [good EXCEPT ![b] = g] /\ tk' = [tk EXCEPT ![b] = t]
  /\ ino' = [ino EXCEPT ![b] = nextino + 1] /\ nextino' = nextino + 1
  /\ dur' = [dur EXCEPT ![b] = FALSE] /\ clock' = NextClock /\ exts' = exts + 1
  /\ UNCHANGED <<pres, ent, cmv>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, fails, ticks, reopens, open, skips, refusals>>

\* outside delete (no forget)
ExtDelete(b) ==
  /\ ExtOK(b) /\ pres[b]
  /\ pres' = [pres EXCEPT ![b] = FALSE] /\ dur' = [dur EXCEPT ![b] = FALSE]
  /\ good' = [good EXCEPT ![b] = FALSE] /\ exts' = exts + 1
  /\ UNCHANGED <<ino, tk, clock, nextino, ent, cmv>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, fails, ticks, reopens, open, skips, refusals>>

\* outside create at an absent path, inode fresh or reused, not fsynced
ExtCreate(b) ==
  /\ ExtOK(b) /\ ~pres[b]
  /\ \E g \in BOOLEAN, t \in ExtT(b), i \in NewIno(b):
       good' = [good EXCEPT ![b] = g] /\ tk' = [tk EXCEPT ![b] = t] /\ ino' = [ino EXCEPT ![b] = i]
  /\ nextino' = nextino + 1
  /\ pres' = [pres EXCEPT ![b] = TRUE] /\ dur' = [dur EXCEPT ![b] = FALSE]
  /\ clock' = NextClock /\ exts' = exts + 1
  /\ UNCHANGED <<ent, cmv>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, fails, ticks, reopens, open, skips, refusals>>

\* power loss: a non-durable file vanishes, or keeps its metadata (same stamp) with lost
\* or intact data; durable files stay; the process dies (table gone unless m_persist);
\* the new process reopens the session (REOPEN "forget": open clears even a persisted
\* table) and restarts the in-flight commit
Crash ==
  /\ crashes < MaxCrash /\ crashes' = crashes + 1
  /\ \E fate \in [B -> {"gone", "bad", "kept"}]:
       /\ pres' = [b \in B |-> IF pres[b] /\ ~dur[b] THEN fate[b] # "gone" ELSE pres[b]]
       /\ good' = [b \in B |-> IF pres[b] /\ ~dur[b] THEN fate[b] = "kept" /\ good[b] ELSE good[b]]
  /\ dur' = [b \in B |-> pres'[b]]
  /\ ent' = IF MUT = "m_persist" /\ REOPEN = "keep" THEN ent ELSE [b \in B |-> NONE]
  /\ todo' = (IF phase = "run" THEN crefs ELSE todo) /\ step' = "idle" /\ pb' = 0 /\ pst' = NONE
  /\ sk' = {}
  /\ open' = TRUE
  /\ UNCHANGED <<ino, tk, clock, nextino, cur, phase, crefs>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, fails, exts, ticks, reopens, skips, refusals>>

Next ==
  \/ Begin \/ Record \/ Publish \/ Tick \/ Close \/ Reopen \/ Crash
  \/ \E b \in B: \/ Skip(b) \/ VerifyRefuse(b) \/ SyncExisting(b) \/ SyncExistingFail(b)
                 \/ WriteNew(b) \/ WriteNewFail(b) \/ Cleanup(b)
                 \/ ExtRewrite(b) \/ ExtReplace(b) \/ ExtDelete(b) \/ ExtCreate(b)

Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ pres \in [B -> BOOLEAN] /\ good \in [B -> BOOLEAN] /\ dur \in [B -> BOOLEAN]
  /\ todo \subseteq crefs /\ step \in {"idle", "rec"}
  /\ \A b \in B: dur[b] => pres[b]

\* the safety property, stated for the skip: no commit is acked while a blob it skipped
\* (trusted from the table instead of fsyncing) is not durable. Blobs it fsynced are the
\* base code's case; with no outside writer AckedDurable covers all of them after a crash.
NoAckNonDurable == ~badnd
\* integrity: no commit is acked while a blob it skipped holds other bytes (the base
\* code's verify compare at :3672-3682 would have refused that commit with InvalidData)
NoAckForeign == ~badfg
\* with no outside writer: after any crash every acked reference is present, ours, durable
AckedDurable == \A b \in arefs: pres[b] /\ good[b] /\ dur[b]
\* an entry only ever describes a durable file of ours (no outside writer)
EntrySound == \A b \in B: (ent[b] # NONE /\ pres[b] /\ ent[b] = Stamp(b)) => (dur[b] /\ good[b])
\* witnesses (expected VIOLATED): the skip path runs; a crash after a skip-acked commit
W_NoSkip == skips = 0
W_NoCrashAfterSkipAck == ~(crashes > 0 /\ skips > 0 /\ acked > 0)
=============================================================================
