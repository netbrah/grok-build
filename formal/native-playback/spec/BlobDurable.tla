------------------------------ MODULE BlobDurable ------------------------------
(* n4 fix shape: a blob store with a per-blob "already durable" flag so a   *)
(* commit skips re-syncing blobs it knows are durable.                       *)
(* Prod at 6927f506 (crates/codegen/xai-grok-shell/src/session/storage/      *)
(* jsonl/mod.rs): every commit passes every checkpoint.blobs entry to        *)
(* s3_write_file (:2107-2127 projection, :2412-2421 checkpoint); an existing *)
(* immutable file is re-read, fsynced and its parent dir fsynced             *)
(* (:3531-3553); a new one is tmp+write+fsync+rename+dir fsync (:3561-3582). *)
(* The authority is published last (:2210-2215) and only then acked.         *)
(* A blob is named by its content digest ({hash}.json), so "a file with     *)
(* this name exists" is dedup by content hash.                               *)
EXTENDS Naturals, FiniteSets

CONSTANTS
  MODE,      \* "resync": 6927f506, flag ignored, every referenced blob is (re)synced
             \* "safe":   skip iff flag; flag set only after the sync step returns;
             \*           flags are process memory, cleared on crash/reopen
             \* "m_early": flag set when the write is issued, before fsync completes
             \* "m_cache": flag survives a crash / reopen
             \* "m_hash":  a blob whose file exists (same digest) is taken as durable
  NB,        \* blobs (digests)
  NC,        \* commits
  MaxCrash, MaxFail, MaxOther

B == 1..NB

VARIABLES
  disk,     \* [B -> {"absent", "volatile", "durable"}]; volatile = written, not yet fsynced
            \* (file + dir); a crash drops it
  flag,     \* [B -> BOOLEAN] "already durable"
  cur,      \* commit being built, NC + 1 = finished
  phase,    \* "start" | "run"
  crefs,    \* blobs the current commit references
  todo,     \* referenced blobs not yet handled in this attempt
  wip,      \* blob between write and sync, 0 = none
  arefs,    \* blobs referenced by the published authority (last acked commit)
  acked,    \* commits acked
  crashes, fails, others,
  syncs, skips

bv == <<disk, flag, cur, phase, crefs, todo, wip, arefs, acked, crashes, fails, others, syncs, skips>>

Init ==
  /\ disk = [b \in B |-> "absent"] /\ flag = [b \in B |-> FALSE]
  /\ cur = 1 /\ phase = "start" /\ crefs = {} /\ todo = {} /\ wip = 0
  /\ arefs = {} /\ acked = 0
  /\ crashes = 0 /\ fails = 0 /\ others = 0 /\ syncs = 0 /\ skips = 0

\* a commit references any non-empty set of blobs (retained + new)
Begin ==
  /\ phase = "start" /\ cur <= NC
  /\ \E R \in (SUBSET B) \ {{}}: crefs' = R /\ todo' = R
  /\ phase' = "run"
  /\ UNCHANGED <<disk, flag, cur, wip, arefs, acked, crashes, fails, others, syncs, skips>>

Trusted(b) ==
  CASE MODE = "resync" -> FALSE
    [] MODE = "m_hash" -> flag[b] \/ disk[b] # "absent"
    [] OTHER           -> flag[b]

Skip(b) ==
  /\ phase = "run" /\ wip = 0 /\ b \in todo /\ Trusted(b)
  /\ todo' = todo \ {b} /\ skips' = skips + 1
  /\ flag' = IF MODE = "m_hash" THEN [flag EXCEPT ![b] = TRUE] ELSE flag
  /\ UNCHANGED <<disk, cur, phase, crefs, wip, arefs, acked, crashes, fails, others, syncs>>

\* write if absent (an existing file is re-read and re-synced instead, :3531-3553)
Issue(b) ==
  /\ phase = "run" /\ wip = 0 /\ b \in todo /\ ~Trusted(b)
  /\ disk' = IF disk[b] = "absent" THEN [disk EXCEPT ![b] = "volatile"] ELSE disk
  /\ flag' = IF MODE = "m_early" THEN [flag EXCEPT ![b] = TRUE] ELSE flag
  /\ wip' = b
  /\ UNCHANGED <<cur, phase, crefs, todo, arefs, acked, crashes, fails, others, syncs, skips>>

\* file fsync + parent dir fsync returned
Sync ==
  /\ wip # 0
  /\ disk' = [disk EXCEPT ![wip] = "durable"]
  /\ flag' = IF MODE = "resync" THEN flag ELSE [flag EXCEPT ![wip] = TRUE]
  /\ todo' = todo \ {wip} /\ wip' = 0 /\ syncs' = syncs + 1
  /\ UNCHANGED <<cur, phase, crefs, arefs, acked, crashes, fails, others, skips>>

\* fsync error / timeout: the commit returns an error and is retried from the top
\* (native_io_error :3502-3511); the process lives on, so flags stay
SyncFail ==
  /\ wip # 0 /\ fails < MaxFail
  /\ fails' = fails + 1 /\ wip' = 0 /\ todo' = crefs
  /\ UNCHANGED <<disk, flag, cur, phase, crefs, arefs, acked, crashes, others, syncs, skips>>

\* authority rename + dir sync (:2210-2215), then the ack (:2220)
Publish ==
  /\ phase = "run" /\ todo = {} /\ wip = 0
  /\ arefs' = crefs /\ acked' = acked + 1 /\ cur' = cur + 1 /\ phase' = "start"
  /\ UNCHANGED <<disk, flag, crefs, todo, wip, crashes, fails, others, syncs, skips>>

\* another writer leaves a same-digest file not yet synced (e.g. the dropped blocking task
\* of a timed-out ack, PersistAck.tla BgLand, between rename and dir fsync)
Other ==
  /\ others < MaxOther
  /\ \E b \in B: disk[b] = "absent" /\ disk' = [disk EXCEPT ![b] = "volatile"]
  /\ others' = others + 1
  /\ UNCHANGED <<flag, cur, phase, crefs, todo, wip, arefs, acked, crashes, fails, syncs, skips>>

\* crash + reopen: unsynced data is lost; reopen cleanup may drop blobs the published
\* authority does not reference (s3_cleanup :3884, :2088); the in-flight commit restarts
Crash ==
  /\ crashes < MaxCrash
  /\ \E del \in SUBSET (B \ arefs):
       disk' = [b \in B |-> IF disk[b] = "volatile" \/ b \in del THEN "absent" ELSE disk[b]]
  /\ flag' = IF MODE = "m_cache" THEN flag ELSE [b \in B |-> FALSE]
  /\ wip' = 0 /\ todo' = IF phase = "run" THEN crefs ELSE todo
  /\ crashes' = crashes + 1
  /\ UNCHANGED <<cur, phase, crefs, arefs, acked, fails, others, syncs, skips>>

Next == Begin \/ Sync \/ SyncFail \/ Publish \/ Other \/ Crash
        \/ \E b \in B: Skip(b) \/ Issue(b)

Spec == Init /\ [][Next]_bv

TypeOK ==
  /\ disk \in [B -> {"absent", "volatile", "durable"}] /\ flag \in [B -> BOOLEAN]
  /\ todo \subseteq crefs /\ wip \in 0..NB

\* acked only if every blob the published authority references is durable, after any crash
AckedDurable == \A b \in arefs: disk[b] = "durable"
\* the flag never claims more than the disk has
FlagSound == \A b \in B: flag[b] => disk[b] = "durable"
\* witnesses (expected VIOLATED): the skip path runs; a crash after an ack is reachable
W_NoSkip == skips = 0
W_NoCrashAfterAck == ~(crashes > 0 /\ acked > 0)
=============================================================================
