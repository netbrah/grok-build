------------------------------ MODULE BlobReopen -------------------------------
(* BlobStamp-family model of the first native commit after a session opens,   *)
(* grok-build#46 head 8797ed84 (stamp table with fd stamps (C1), forget on     *)
(* open (C2), verify read kept on reuse, reuse off without unix identity).     *)
(* BlobStamp.tla and its receipts are unchanged; this module adds what that    *)
(* model abstracts away: process boundaries, the page cache vs stable media,   *)
(* a separate directory entry barrier, the authority file, and the cost of     *)
(* the first commit's ack window (xai-chat-state actor/mod.rs:1501-1521, 5 s   *)
(* plus one 5 s retry).                                                        *)
(* File state per dependency b:                                                *)
(*   vis[b]  what a read sees now (page cache included): none | ours | foreign *)
(*   sd[b]   the data on stable media: none | ours | foreign                   *)
(*   se[b]   the directory entry is on stable media                            *)
(*   st[b]   the stamp (dev, ino, size, times) as a version number             *)
(* Durable(b) == vis = sd = ours /\ se.                                        *)
(* A process crash keeps vis/sd/se (the kernel keeps the page cache); a power  *)
(* loss replaces vis by what stable media holds (an entry with lost data reads *)
(* back as foreign bytes, which the byte check refuses).                       *)
(* DESIGN:                                                                     *)
(*   prod        8797ed84: empty table in a new process, forget on reopen;     *)
(*               every retained dependency is verified, file-synced and        *)
(*               dir-synced inside the first commit's ack window               *)
(*   open        re-establish at open: verify + file sync (+ dir sync) each   *)
(*               dependency of the visible authority, record the fd stamp,     *)
(*               all before registration and outside any ack window; Begin     *)
(*               waits for it                                                  *)
(*   lazy_gate   the same work in the background; Begin waits for it           *)
(*   lazy_nogate the same work in the background; Begin does not wait          *)
(*   seed        (a) on open, trust each dependency of the visible authority   *)
(*               whose bytes match (no barrier), record its stamp              *)
(*   seed_exist  mutant of seed: trust any present file whose bytes match      *)
(*               (inferred from existence + digest, rule 3)                    *)
(*   barrier_fs  one filesystem barrier at open (Linux syncfs ASSUMED to make  *)
(*               every visible file and entry stable), then seed               *)
(*   barrier_dir one directory fsync at open (entries only), then seed         *)
(*   epoch       (3) in-process reopen keeps the table when the per-session    *)
(*               open epoch matches (no other grok process opened it); a new   *)
(*               process starts empty, as prod                                 *)
(* DIRONCE  (b) one directory sync after all file syncs of a commit (or of the *)
(*          open re-establish), before the authority rename, instead of one    *)
(*          per dependency                                                     *)
(* PLAT     unix | nonunix (forgeable stamp, reuse on, b1bac6cc) |             *)
(*          nonunix_off (8797ed84: no stamp, reuse off)                        *)
(* EXTW     none (A1 strict) | closed (outside writer only while no process    *)
(*          has the session open) | open (also between commits: not A1)        *)
(* CRASH    proc | power | both                                                *)
(* OPENFAIL fallback (the commit then does the prod work in its window) |      *)
(*          refuse (Selected native refused until the next open)               *)
EXTENDS Naturals, FiniteSets

CONSTANTS DESIGN, DIRONCE, GRAIN, PLAT, EXTW, CRASH, OPENFAIL,
          NB, NC, MaxCrash, MaxExt, MaxReopen, MaxFail, KR

B == 1..NB
NONE == 99

VARIABLES
  vis, sd, se, st, av, sa,          \* file system: deps, visible and stable authority refs
  ent,                               \* stamp table (process memory)
  ph, inproc, ostate, otodo, opend,  \* session/process phase and the open re-establish
  crefs, todo, pdir, ret, wsync, wret, cur, \* commit in progress and its ack-window cost
  arefs, acked, badnd, badfg, crashes, exts, reopens, fails, opens, aac, osync

fsv == <<vis, sd, se, st, av, sa>>
opv == <<ph, inproc, ostate, otodo, opend>>
cmv == <<crefs, todo, pdir, ret, wsync, wret, cur>>
ghv == <<arefs, acked, badnd, badfg, crashes, exts, reopens, fails, opens, aac, osync>>
vars == <<fsv, ent, opv, cmv, ghv>>

Present(b) == vis[b] # "none"
Durable(b) == vis[b] = "ours" /\ sd[b] = "ours" /\ se[b]
Reuse == PLAT # "nonunix_off"
Hit(b) == Reuse /\ ent[b] = st[b] /\ Present(b)
DirAll == [b \in B |-> Present(b)]
Cnt(S) == Cardinality(S)
BG == DESIGN \in {"lazy_gate", "lazy_nogate"}
SYNCOPEN == DESIGN \in {"open", "lazy_gate", "lazy_nogate"}
SEEDS == DESIGN \in {"seed", "seed_exist", "barrier_fs", "barrier_dir"}
FS == IF DIRONCE THEN 1 ELSE 2   \* syncs per dependency: file, plus its parent dir unless DIRONCE

Init ==
  /\ vis = [b \in B |-> "none"] /\ sd = [b \in B |-> "none"] /\ se = [b \in B |-> FALSE]
  /\ st = [b \in B |-> 0] /\ av = {} /\ sa = {}
  /\ ent = [b \in B |-> NONE]
  /\ ph = "ready" /\ inproc = FALSE /\ ostate = "done" /\ otodo = {} /\ opend = {}
  /\ crefs = {} /\ todo = {} /\ pdir = {} /\ ret = {} /\ wsync = 0 /\ wret = 0 /\ cur = 0
  /\ arefs = {} /\ acked = 0 /\ badnd = FALSE /\ badfg = FALSE /\ crashes = 0 /\ exts = 0
  /\ reopens = 0 /\ fails = 0 /\ opens = 1 /\ aac = 0 /\ osync = 0

\* what gates the first commit (Begin = registration + projection commit)
Gate ==
  IF DESIGN \in {"open", "lazy_gate"}
  THEN ostate = "done" \/ (ostate = "failed" /\ OPENFAIL = "fallback")
  ELSE ostate = "done"

Begin ==
  /\ ph = "ready" /\ Gate /\ cur < NC
  /\ \E N \in SUBSET B:
       /\ (av \cup N) # {}
       /\ crefs' = av \cup N /\ todo' = av \cup N
       /\ ret' = {b \in av: Present(b)}   \* retained: named by the visible authority
  /\ ph' = "commit" /\ pdir' = {} /\ wsync' = 0 /\ wret' = 0
  /\ UNCHANGED <<fsv, ent, inproc, ostate, otodo, opend, cur, ghv>>

Abort == /\ ph' = "ready" /\ todo' = {} /\ pdir' = {} /\ cur' = cur + 1

\* s3_write_file existing file: verify read; different bytes -> InvalidData, commit fails
Refuse(b) ==
  /\ ph = "commit" /\ b \in todo /\ Present(b) /\ vis[b] # "ours"
  /\ Abort /\ ent' = [ent EXCEPT ![b] = NONE]
  /\ UNCHANGED <<fsv, inproc, ostate, otodo, opend, crefs, ret, wsync, wret, ghv>>

\* bytes match and the table entry matches the path stat: skip both barriers (:3706-3707)
Skip(b) ==
  /\ ph = "commit" /\ b \in todo /\ vis[b] = "ours" /\ Hit(b)
  /\ todo' = todo \ {b}
  /\ UNCHANGED <<fsv, ent, opv, crefs, pdir, ret, wsync, wret, cur, ghv>>

\* bytes match, no entry: fsync the file, then (unless DIRONCE) the parent dir, remember fd stamp
SyncEx(b) ==
  /\ ph = "commit" /\ b \in todo /\ vis[b] = "ours" /\ ~Hit(b)
  /\ sd' = [sd EXCEPT ![b] = "ours"]
  /\ IF DIRONCE
     THEN /\ pdir' = pdir \cup {b} /\ UNCHANGED <<se, ent>>
     ELSE /\ se' = DirAll /\ ent' = [ent EXCEPT ![b] = IF Reuse THEN st[b] ELSE NONE]
          /\ UNCHANGED pdir
  /\ todo' = todo \ {b}
  /\ wsync' = wsync + FS /\ wret' = wret + (IF b \in ret THEN FS ELSE 0)
  /\ UNCHANGED <<vis, st, av, sa, opv, crefs, ret, cur, ghv>>

\* new file: tmp write + fsync + rename (+ dir fsync unless DIRONCE), remember fd stamp
WriteNew(b) ==
  /\ ph = "commit" /\ b \in todo /\ ~Present(b)
  /\ vis' = [vis EXCEPT ![b] = "ours"] /\ sd' = [sd EXCEPT ![b] = "ours"]
  /\ st' = [st EXCEPT ![b] = st[b] + 1]
  /\ IF DIRONCE
     THEN /\ pdir' = pdir \cup {b} /\ UNCHANGED <<se, ent>>
     ELSE /\ se' = [x \in B |-> IF x = b THEN TRUE ELSE Present(x)]
          /\ ent' = [ent EXCEPT ![b] = IF Reuse THEN st[b] + 1 ELSE NONE]
          /\ UNCHANGED pdir
  /\ todo' = todo \ {b} /\ wsync' = wsync + FS
  /\ UNCHANGED <<av, sa, opv, crefs, ret, wret, cur, ghv>>

\* (b) the one directory barrier of the commit, before the authority rename; records after it
DirOnce ==
  /\ DIRONCE /\ ph = "commit" /\ todo = {} /\ pdir # {}
  /\ se' = DirAll
  /\ ent' = [b \in B |-> IF b \in pdir /\ Reuse THEN st[b] ELSE ent[b]]
  /\ pdir' = {} /\ wsync' = wsync + 1 /\ wret' = wret + (IF pdir \cap ret # {} THEN 1 ELSE 0)
  /\ UNCHANGED <<vis, sd, st, av, sa, opv, crefs, todo, ret, cur, ghv>>

\* a barrier fails: the commit errors, nothing is recorded for b; the file barrier may have
\* completed, a new file may already be renamed (data synced, entry not stable)
Fail(b) ==
  /\ ph = "commit" /\ b \in todo /\ ~Hit(b) /\ fails < MaxFail /\ fails' = fails + 1
  /\ \/ /\ Present(b) /\ vis[b] = "ours" /\ sd' \in {sd, [sd EXCEPT ![b] = "ours"]}
        /\ UNCHANGED <<vis, st>>
     \/ /\ ~Present(b) /\ \E v \in {"none", "ours"}:
             /\ vis' = [vis EXCEPT ![b] = v]
             /\ sd' = [sd EXCEPT ![b] = IF v = "ours" THEN "ours" ELSE sd[b]]
             /\ st' = [st EXCEPT ![b] = st[b] + 1]
  /\ Abort
  /\ UNCHANGED <<se, av, sa, ent, inproc, ostate, otodo, opend, crefs, ret, wsync, wret>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, exts, reopens, opens, aac, osync>>

\* authority: tmp write + fsync + rename (the new checkpoint becomes visible)
Rename ==
  /\ ph = "commit" /\ todo = {} /\ pdir = {}
  /\ av' = crefs /\ ph' = "renamed" /\ wsync' = wsync + 1
  /\ UNCHANGED <<vis, sd, se, st, sa, ent, inproc, ostate, otodo, opend, crefs, todo, pdir, ret, wret, cur, ghv>>

\* head dir sync, then the ack; ghosts record what the ack covered
Ack ==
  /\ ph = "renamed"
  /\ sa' = av /\ wsync' = wsync + 1
  /\ badnd' = (badnd \/ \E b \in crefs: ~Durable(b))
  /\ badfg' = (badfg \/ \E b \in crefs: vis[b] # "ours")
  /\ arefs' = crefs /\ acked' = acked + 1 /\ aac' = aac + 1 /\ cur' = cur + 1 /\ ph' = "ready"
  /\ UNCHANGED <<vis, sd, se, st, av, ent, inproc, ostate, otodo, opend, crefs, todo, pdir, ret, wret>>
  /\ UNCHANGED <<crashes, exts, reopens, fails, opens, osync>>

\* ---------------------------------------------------------------- open ----
SeedSet ==
  IF DESIGN = "seed_exist" THEN {b \in B: vis[b] = "ours"}
  ELSE {b \in av: vis[b] = "ours"}

Open ==
  /\ ph = "closed"
  /\ opens' = opens + 1 /\ aac' = 0
  /\ LET keep == inproc /\ DESIGN = "epoch"
         base == IF keep THEN ent ELSE [b \in B |-> NONE]
     IN
     CASE DESIGN \in {"prod", "epoch"} ->
            /\ ent' = base /\ ostate' = "done" /\ ph' = "ready" /\ otodo' = {}
            /\ UNCHANGED <<fsv, osync>>
       [] DESIGN = "open" ->
            /\ ent' = base /\ ostate' = "none" /\ ph' = "opening"
            /\ otodo' = {b \in av: Present(b)} /\ UNCHANGED <<fsv, osync>>
       [] DESIGN = "lazy_gate" ->
            /\ ent' = base /\ ostate' = "none" /\ ph' = "ready"
            /\ otodo' = {b \in av: Present(b)} /\ UNCHANGED <<fsv, osync>>
       [] DESIGN = "lazy_nogate" ->
            /\ ent' = base /\ ostate' = "done" /\ ph' = "ready"
            /\ otodo' = {b \in av: Present(b)} /\ UNCHANGED <<fsv, osync>>
       [] DESIGN \in {"seed", "seed_exist"} ->
            /\ ent' = [b \in B |-> IF b \in SeedSet /\ Reuse THEN st[b] ELSE NONE]
            /\ ostate' = "done" /\ ph' = "ready" /\ otodo' = {} /\ UNCHANGED <<fsv, osync>>
       [] DESIGN = "barrier_fs" ->
            /\ sd' = [b \in B |-> IF Present(b) THEN vis[b] ELSE sd[b]] /\ se' = DirAll /\ sa' = av
            /\ ent' = [b \in B |-> IF b \in SeedSet /\ Reuse THEN st[b] ELSE NONE]
            /\ ostate' = "done" /\ ph' = "ready" /\ otodo' = {} /\ osync' = osync + 1
            /\ UNCHANGED <<vis, st, av>>
       [] DESIGN = "barrier_dir" ->
            /\ se' = DirAll /\ sa' = av
            /\ ent' = [b \in B |-> IF b \in SeedSet /\ Reuse THEN st[b] ELSE NONE]
            /\ ostate' = "done" /\ ph' = "ready" /\ otodo' = {} /\ osync' = osync + 1
            /\ UNCHANGED <<vis, sd, st, av>>
  /\ opend' = {}
  /\ UNCHANGED <<inproc, cmv, arefs, acked, badnd, badfg, crashes, exts, reopens, fails>>

\* the re-establish step (foreground for open, background for lazy): per dependency
OpenStep(b) ==
  /\ SYNCOPEN /\ b \in otodo
  /\ IF DESIGN = "open" THEN ph = "opening" ELSE ph \in {"ready", "commit", "renamed"}
  /\ IF vis[b] = "ours"
     THEN /\ sd' = [sd EXCEPT ![b] = "ours"]
          /\ IF DIRONCE
             THEN /\ opend' = opend \cup {b} /\ UNCHANGED <<se, ent>>
             ELSE /\ se' = DirAll /\ ent' = [ent EXCEPT ![b] = IF Reuse THEN st[b] ELSE NONE]
                  /\ UNCHANGED opend
          /\ otodo' = otodo \ {b} /\ osync' = osync + FS
          /\ UNCHANGED <<ostate, ph>>
     ELSE \* a missing or foreign dependency: the re-establish fails (the session's native
          \* history is unreadable); the next commit or load refuses it as today
          /\ ostate' = IF DESIGN = "lazy_nogate" THEN ostate ELSE "failed"
          /\ otodo' = {} /\ opend' = {}
          /\ ph' = IF DESIGN = "open" THEN "ready" ELSE ph
          /\ UNCHANGED <<sd, se, ent, osync>>
  /\ UNCHANGED <<vis, st, av, sa, inproc, cmv, arefs, acked, badnd, badfg, crashes, exts, reopens, fails, opens, aac>>

OpenDir ==
  /\ SYNCOPEN /\ DIRONCE /\ otodo = {} /\ opend # {}
  /\ IF DESIGN = "open" THEN ph = "opening" ELSE ph \in {"ready", "commit", "renamed"}
  /\ se' = DirAll /\ ent' = [b \in B |-> IF b \in opend /\ Reuse THEN st[b] ELSE ent[b]]
  /\ opend' = {} /\ osync' = osync + 1
  /\ UNCHANGED <<vis, sd, st, av, sa, ph, inproc, ostate, otodo, cmv>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, exts, reopens, fails, opens, aac>>

OpenDone ==
  /\ DESIGN \in {"open", "lazy_gate"} /\ ostate = "none" /\ otodo = {} /\ opend = {}
  /\ ostate' = "done" /\ ph' = IF ph = "opening" THEN "ready" ELSE ph
  /\ UNCHANGED <<fsv, ent, inproc, otodo, opend, cmv, ghv>>

\* the re-establish times out or a barrier fails: entries already recorded (after both
\* barriers) stay; the rest is dropped
OpenTimeout ==
  /\ SYNCOPEN /\ (otodo \cup opend) # {} /\ fails < MaxFail /\ fails' = fails + 1
  /\ IF DESIGN = "open" THEN ph = "opening" ELSE ph \in {"ready", "commit", "renamed"}
  /\ ostate' = IF DESIGN = "lazy_nogate" THEN ostate ELSE "failed"
  /\ otodo' = {} /\ opend' = {} /\ ph' = IF ph = "opening" THEN "ready" ELSE ph
  /\ UNCHANGED <<fsv, ent, inproc, cmv>>
  /\ UNCHANGED <<arefs, acked, badnd, badfg, crashes, exts, reopens, opens, aac, osync>>

\* in-process close of the session (the store static keeps the table)
Close ==
  /\ ph = "ready" /\ reopens < MaxReopen /\ reopens' = reopens + 1
  /\ ph' = "closed" /\ inproc' = TRUE /\ otodo' = {} /\ opend' = {} /\ ostate' = "none"
  /\ UNCHANGED <<fsv, ent, cmv, arefs, acked, badnd, badfg, crashes, exts, fails, opens, aac, osync>>

CrashReset ==
  /\ ph' = "closed" /\ inproc' = FALSE /\ ostate' = "none" /\ otodo' = {} /\ opend' = {}
  /\ ent' = [b \in B |-> NONE] /\ todo' = {} /\ pdir' = {}
  /\ crashes' = crashes + 1
  /\ cur' = IF ph \in {"commit", "renamed"} THEN cur + 1 ELSE cur

\* process crash: the page cache, stable media and entries are unchanged
ProcCrash ==
  /\ CRASH \in {"proc", "both"} /\ crashes < MaxCrash /\ ph # "closed"
  /\ CrashReset
  /\ UNCHANGED <<fsv, crefs, ret, wsync, wret, arefs, acked, badnd, badfg, exts, reopens, fails, opens, aac, osync>>

\* power loss: reads now return what stable media holds
PowerLoss ==
  /\ CRASH \in {"power", "both"} /\ crashes < MaxCrash
  /\ vis' = [b \in B |-> IF se[b] /\ vis[b] # "none"
                         THEN (IF sd[b] = "none" THEN "foreign" ELSE sd[b]) ELSE "none"]
  /\ sd' = [b \in B |-> IF se[b] /\ vis[b] # "none" THEN sd[b] ELSE "none"]
  /\ se' = [b \in B |-> se[b] /\ vis[b] # "none"]
  /\ av' = sa
  /\ CrashReset
  /\ UNCHANGED <<st, sa, crefs, ret, wsync, wret, arefs, acked, badnd, badfg, exts, reopens, fails, opens, aac, osync>>

\* ------------------------------------------------------------ outsider ----
ExtOK == exts < MaxExt /\
  \/ EXTW = "closed" /\ ph = "closed"
  \/ EXTW = "open" /\ ph \in {"closed", "ready"}
\* the stamp an outside modification leaves: new, or (coarse tick, or non-unix utimes) the old one
ExtSt(b) == IF GRAIN = "coarse" \/ PLAT # "unix" THEN {st[b], st[b] + 1} ELSE {st[b] + 1}

\* same-size rewrite in place (same bytes or not), not synced: stable data may be lost
ExtRewrite(b) ==
  /\ ExtOK /\ Present(b) /\ exts' = exts + 1
  /\ \E v \in {"ours", "foreign"}, d \in {sd[b], "none"}, s \in ExtSt(b):
       vis' = [vis EXCEPT ![b] = v] /\ sd' = [sd EXCEPT ![b] = d] /\ st' = [st EXCEPT ![b] = s]
  /\ UNCHANGED <<se, av, sa, ent, opv, cmv, arefs, acked, badnd, badfg, crashes, reopens, fails, opens, aac, osync>>

\* copy into an absent path (a restore or sync tool), not synced
ExtCopy(b) ==
  /\ ExtOK /\ ~Present(b) /\ exts' = exts + 1
  /\ \E v \in {"ours", "foreign"}: vis' = [vis EXCEPT ![b] = v]
  /\ st' = [st EXCEPT ![b] = st[b] + 1]
  /\ UNCHANGED <<sd, se, av, sa, ent, opv, cmv, arefs, acked, badnd, badfg, crashes, reopens, fails, opens, aac, osync>>

Next ==
  \/ Begin \/ DirOnce \/ Rename \/ Ack \/ Open \/ OpenDir \/ OpenDone \/ OpenTimeout
  \/ Close \/ ProcCrash \/ PowerLoss
  \/ \E b \in B: \/ Refuse(b) \/ Skip(b) \/ SyncEx(b) \/ WriteNew(b) \/ Fail(b)
                 \/ OpenStep(b) \/ ExtRewrite(b) \/ ExtCopy(b)

Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ vis \in [B -> {"none", "ours", "foreign"}] /\ sd \in [B -> {"none", "ours", "foreign"}]
  /\ se \in [B -> BOOLEAN] /\ av \subseteq B /\ sa \subseteq B /\ todo \subseteq crefs

\* no commit is acked while a dependency it names is not durable / not ours
NoAckNonDurable == ~badnd
NoAckForeign == ~badfg
\* with no outside writer: after any crash every acked reference is durable
AckedDurable == \A b \in arefs: Durable(b)
\* rule 1 restated: an entry that matches is a durable file of ours (no outside writer)
EntrySound == \A b \in B: Hit(b) => Durable(b)
\* cost: no barrier on a dependency that already existed when the commit began
NoRetainedSyncInWindow == wret = 0
\* cost bound: at most KR retained-dependency syncs inside one ack window
RetainedSyncLE == wret <= KR
\* witnesses (expected violated): a commit acks after a reopen or restart
W_AckAfterReopen == ~(opens >= 2 /\ aac >= 1)
=============================================================================
