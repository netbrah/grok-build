---- MODULE SpawnMissing ----
\* #51 5b3d0d73b item (1) (RED 672f3ed9, GREEN 13253394): the plain arm of the guarded replace
\* (jsonl/mod.rs:2410-2466) over a missing chat file. Code order, under the history lock: the
\* compound/legacy-head refusal (:2426-2452; a legacy head beside a missing chat file refuses,
\* legacy_head_describes_chat :3751-3769 `fs::read` Err -> true), then missing_and_empty
\* (:2456-2462: before.byte_len = 0, before.raw_digest = digest(""), symlink_metadata NotFound),
\* else read_before (:2394-2409, NotFound -> StaleHistory), then the pre-strip backup (:2463-2465),
\* then write_bytes_atomic (:2466). The quarantine of a lossy load is a copy (durable_quarantine
\* :3835-3869): the chat file stays.
\* Disk histories: "none" (missing) | "E" (empty file) | "X" (non-empty) | "Xc" (X with a corrupt
\* line). bef = the raw bytes memory's load read (c_raw), mem = memory's history.
\* MISS: "stale" (before 13253394: missing always refuses) | "empty" (shipped) | "any" (mutant:
\* missing is the empty history whatever `before` says). QMOVE: hypothetical quarantine by move.
EXTENDS Naturals
CONSTANTS START, MISS, AUTH, DEL, QMOVE
VARIABLES disk, bef, mem, qcopy, pc, landed, unguarded, lost, resurrect, deleted
vars == <<disk, bef, mem, qcopy, pc, landed, unguarded, lost, resurrect, deleted>>

TypeOK == disk \in {"none", "E", "X", "Xc", "R"} /\ bef \in {"E", "X", "Xc"} /\ mem \in {"E", "X", "Xl"}
          /\ pc \in {"load", "inst", "done"}

Init == /\ disk = (CASE START = "fresh" -> "none" [] START = "emptyfile" -> "E"
                        [] START = "resume" -> "X" [] OTHER -> "Xc")
        /\ bef = "E" /\ mem = "E" /\ qcopy = FALSE /\ pc = "load"
        /\ landed = FALSE /\ unguarded = FALSE /\ lost = FALSE /\ resurrect = FALSE /\ deleted = FALSE

\* the load: raw bytes pinned as before; a corrupt line is quarantined (copy, or move under QMOVE)
Load == pc = "load" /\ pc' = "inst"
        /\ bef' = (CASE disk \in {"none", "E"} -> "E" [] disk = "X" -> "X" [] OTHER -> "Xc")
        /\ mem' = (CASE disk \in {"none", "E"} -> "E" [] disk = "X" -> "X" [] OTHER -> "Xl")
        /\ qcopy' = (disk = "Xc")
        /\ disk' = (IF disk = "Xc" /\ QMOVE THEN "none" ELSE disk)
        /\ UNCHANGED <<landed, unguarded, lost, resurrect, deleted>>

\* the chat file is deleted or lost mid-session (a foreign act, or a session delete)
Del == DEL /\ ~deleted /\ pc = "inst" /\ disk # "none" /\ disk' = "none" /\ deleted' = TRUE
       /\ UNCHANGED <<bef, mem, qcopy, pc, landed, unguarded, lost, resurrect>>

Matches == \/ disk = bef
           \/ disk = "none" /\ MISS = "empty" /\ bef = "E"
           \/ disk = "none" /\ MISS = "any"
Inst == pc = "inst" /\ pc' = "done"
        /\ (IF AUTH = "head" /\ disk = "none" THEN UNCHANGED <<disk, landed, unguarded, lost, resurrect>>
           ELSE IF Matches
           THEN /\ disk' = "R" /\ landed' = TRUE
                /\ unguarded' = ~(disk = bef \/ (disk = "none" /\ bef = "E"))
                \* bytes on disk that memory does not hold and no quarantine copy keeps
                /\ lost' = (disk = "Xc" /\ ~qcopy)
                \* a write that recreates a chat file deleted under memory that held history
                /\ resurrect' = (deleted /\ bef # "E")
           ELSE UNCHANGED <<disk, landed, unguarded, lost, resurrect>>)
        /\ UNCHANGED <<bef, mem, qcopy, deleted>>

Next == Load \/ Del \/ Inst \/ (pc = "done" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Load) /\ WF_vars(Inst)

\* the guard is never bypassed: a landed replace saw `before`, or a missing file with empty before
NoBypass == ~unguarded
NoLoss == ~lost
NoResurrect == ~resurrect
\* a fresh spawn's install lands (the RED: the system prompt reaches memory and disk)
FreshLands == (START = "fresh" /\ ~DEL /\ AUTH = "none") => <>landed
====
