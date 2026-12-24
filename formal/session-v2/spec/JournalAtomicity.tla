-------------------------- MODULE JournalAtomicity --------------------------
EXTENDS Naturals, Sequences

CONSTANT Mutant
MaxGen == 3
MaxEntries == 3
SegmentLimit == 16 * 1024 * 1024
InlineLimit == 16 * 1024
Hosts == {"a", "b"}
Process(h, boot, start) ==
    [host |-> h, BootId |-> boot, pid |-> 7, pgid |-> 3, start_time |-> start]

\* One admitted lowercase session ID. O_CREAT|O_EXCL on lease/lease.{gen:06}.json
\* and the fsynced LeaseAcquired are one publication. A failed create grants no rights.
VARIABLES leases, writers, status, disk, synced, draft, queued, blobs
vars == <<leases, writers, status, disk, synced, draft, queued, blobs>>
gen == Len(leases)
owner == leases[gen].holder
Running == status = "running"

\* A process probe is local. Exercise PID reuse and an identical ProcessScope
\* after reboot. A remote observer cannot probe either of these facts.
Probe == CASE status = "crash" -> [owner EXCEPT !.start_time = @ + 1]
           [] status = "power" -> [owner EXCEPT !.BootId = @ + 1]
           [] OTHER -> owner

Init ==
    /\ leases = <<>> /\ writers = {} /\ status = "new"
    /\ disk = <<>> /\ synced = <<>> /\ draft = FALSE
    /\ queued = {} /\ blobs = {}

\* Check a copy-on-write resume and an unguarded v1 rewrite against every
\* reachable disk, even when both binaries open the same cwd and session ID.
V2 == IF Mutant = "M_JA_SharedRoot" THEN "sessions" ELSE "sessions-v2"
LegacySessionIsolation ==
    LET before == [r \in {"sessions", "sessions-v2"} |->
                   [transcript |-> IF r = "sessions" THEN "legacy" ELSE "", journal |-> <<>>]]
        fork == [before EXCEPT ![V2] = [before["sessions"] EXCEPT !.journal = disk]]
        rewrite == [fork EXCEPT !["sessions"].transcript = "v1 write"]
    IN /\ fork["sessions"] = before["sessions"]
       /\ disk # <<>> => rewrite[V2].journal = disk /\ rewrite[V2].transcript = "legacy"

\* disk[g] is a sequence in physical append order across journal.{gen:06}.
\* {seg:04}.{uuid}.jsonl. A lease fixes the writer UUID. Frame checksums
\* are symbolic identities. The first segment includes a near-full prefix.
Last(s) == s[Len(s)]
Frame(s, g, firstSeq, body, bytes) ==
    LET first == s = <<>>
        roll == IF first THEN FALSE ELSE Last(s).used + bytes > SegmentLimit
        seq == IF first THEN firstSeq ELSE Last(s).seq + 1
    IN [gen |-> g, seq |-> seq, crc32c |-> 100 * g + seq, body |-> body,
        bytes |-> bytes,
        seg |-> IF first THEN 1 ELSE Last(s).seg + (IF roll THEN 1 ELSE 0),
        used |-> IF first \/ roll THEN bytes ELSE Last(s).used + bytes,
        prev_seg_end_crc32c |->
            IF roll /\ Mutant # "M_JA_BreakSegmentLink" THEN Last(s).crc32c ELSE 0]

Write(g, body, bytes) ==
    [disk EXCEPT ![g] = Append(@, Frame(@, g, 0, body, bytes))]

\* Pass 1 walks newest to oldest. A missing predecessor, an orphan, a
\* sequence gap or a checksum mismatch invalidates the entire read.
RECURSIVE Bounds(_, _, _)
Bounds(d, g, count) ==
    LET first == d[g][1]
        h == first.body
        p == h.prev_gen
    IN IF h.kind # "LeaseAcquired" \/ first.seq # h.prev_end_seq + 1
          \/ p # g - 1 THEN <<>>
       ELSE IF p = 0 THEN
           IF h.prev_end_seq = 0 /\ h.prev_end_crc32c = 0 THEN <<count>> ELSE <<>>
       ELSE LET n == h.prev_end_seq + 1 - d[p][1].seq
            IN IF n \notin DOMAIN d[p] THEN <<>>
               ELSE IF d[p][n].seq # h.prev_end_seq \/
                       (d[p][n].crc32c # h.prev_end_crc32c /\
                        Mutant # "M_JA_IgnoreSealCRC") THEN <<>>
               ELSE Append(Bounds(d, p, n), count)

\* Pass 2 folds only the verified prefix of each generation.
RECURSIVE Fold(_, _, _)
Fold(d, bounds, g) ==
    IF g = 0 THEN <<>>
    ELSE LET n == IF Mutant = "M_JA_DelayedOldSegmentFrameAccepted"
                  THEN Len(d[g]) ELSE bounds[g]
         IN Fold(d, bounds, g - 1) \o SubSeq(d[g], 1, n)
Scan(d) ==
    IF d = <<>> THEN <<>>
    ELSE LET b == Bounds(d, Len(d), Len(Last(d)))
         IN IF Len(b) # Len(d) THEN <<>> ELSE Fold(d, b, Len(d))

\* The independent acknowledgement log never sees asynchronous NFS delivery.
Bodies(s) == [i \in DOMAIN s |-> s[i].body]
OfKind(s, k) == SelectSeq(s, LAMBDA r : r.kind = k)
Entries == OfKind(synced, "TxBatch")
Moves == OfKind(synced, "BranchHeadMoved")
Answers == OfKind(synced, "ToolResult")
Leaf(s) ==
    LET path == SelectSeq(s, LAMBDA r : r.kind \in {"TxBatch", "BranchHeadMoved"})
    IN IF path = <<>> THEN 0
       ELSE IF Last(path).kind = "BranchHeadMoved" THEN Last(path).leaf_entry_id
       ELSE Last(path).entry_id

Acquire(host, override) ==
    /\ gen < MaxGen
    /\ gen # 0 \/ host = "a"  \* Hosts are symmetric before the first lease.
    /\ IF gen = 0 \/ status = "released" THEN ~override
       ELSE IF host = owner.host THEN
           ~override /\ (Probe # owner \/ Mutant = "M_JA_IgnoreProcessScope")
       ELSE override \/ Mutant = "M_JA_StealRemoteLease"
    /\ LET tail == Scan(disk)
           holder == IF status \in {"power", "crash"} /\ host = owner.host
                     THEN Probe ELSE Process(host, 1, gen + 1)
           lease == [holder |-> holder, override |-> override, prior |-> status]
           h == [kind |-> "LeaseAcquired", prev_gen |-> gen,
                 prev_end_seq |-> IF gen = 0 THEN 0 ELSE Last(tail).seq,
                 prev_end_crc32c |-> IF gen = 0 THEN 0 ELSE Last(tail).crc32c]
           f == Frame(<<>>, gen + 1, h.prev_end_seq + 1, h, SegmentLimit - 512)
       IN /\ leases' = Append(leases, lease)
          /\ writers' = {holder} /\ status' = "running"
          /\ disk' = Append(disk, <<f>>) /\ synced' = Append(synced, h)
    /\ queued' = IF draft THEN queued \cup {gen} ELSE queued
    /\ draft' = FALSE /\ UNCHANGED blobs

\* Two contenders observed the same free slot. The second O_EXCL loses.
Contend ==
    /\ Running
    /\ \E h \in Hosts \ {owner.host} :
         writers' = IF Mutant = "M_JA_NonExclusiveCreate"
                    THEN writers \cup {Process(h, 1, gen + 1)} ELSE writers
    /\ UNCHANGED <<leases, status, disk, synced, draft, queued, blobs>>

\* A buffered turn can leave one or two outstanding physical writes. These
\* writes still target the old inode even after a second change of owner.
Deliver(g) ==
    /\ g \in queued /\ g < gen
    /\ LET s == disk[g]
           body == [kind |-> "TurnCommitted", entry_id |-> 99]
           t == Append(s, Frame(s, g, 0, body, 256))
       IN disk' \in {[disk EXCEPT ![g] = t],
                     [disk EXCEPT ![g] = Append(t, Frame(t, g, 0, body, 256))]}
    /\ queued' = queued \ {g}
    /\ UNCHANGED <<leases, writers, status, synced, draft, blobs>>

DelayedWrite == \E g \in queued : Deliver(g)

\* Each turn has both text and binary payloads. Hashes abstract BLAKE3
\* identities. Re-fsyncing the same immutable blob is idempotent.
Payloads == [kind : {"binary", "text"}, bytes : {InlineLimit, InlineLimit + 1}]
Spill(p) == p.bytes > InlineLimit \/ (Mutant = "M_JA_SpillAtLimit" /\ p.bytes = InlineLimit)
Refs == {p \in Payloads : Spill(p)}
Unanswered == Entries # <<>> /\ Answers = <<>>
Prepare ==
    /\ Running /\ ~draft /\ ~Unanswered /\ Len(Entries) < MaxEntries
    /\ blobs' = IF Mutant = "M_JA_PublishBeforeBlobFsync" THEN blobs ELSE blobs \cup Refs
    /\ draft' = TRUE
    /\ UNCHANGED <<leases, writers, status, disk, synced, queued>>

Fsync(body, bytes) ==
    /\ owner \in writers
    /\ disk' = Write(gen, body, bytes) /\ synced' = Append(synced, body)
    /\ draft' = FALSE /\ UNCHANGED <<leases, queued, blobs>>

Commit ==
    /\ Running /\ draft
    /\ LET e == [kind |-> "TxBatch", entry_id |-> Len(Entries) + 1,
                 parent_entry_id |-> IF Mutant = "M_JA_IgnoreRewind"
                                     THEN Len(Entries) ELSE Leaf(synced),
                 refs |-> Refs, inline |-> Payloads \ Refs,
                 records |-> IF Mutant = "M_JA_PartialTxBatch" THEN <<"TurnCommitted">>
                             ELSE <<"TurnCommitted", "TurnClosed">>]
       IN Fsync(e, 2 * InlineLimit + 256)
    /\ UNCHANGED <<writers, status>>

BranchHeadMoved ==
    /\ Running /\ ~draft /\ ~Unanswered /\ Len(Moves) < 2
    /\ \E id \in (0..Len(Entries)) \ {Leaf(synced)} :
         Fsync([kind |-> "BranchHeadMoved", leaf_entry_id |-> id], 128)
    /\ UNCHANGED <<writers, status>>

\* Turn 1 contains a call. Resume supplies a single interrupted result
\* before accepting new work, even if the recovering process crashes again.
Answer ==
    /\ Running
    /\ Unanswered \/ (Mutant = "M_JA_DuplicateRecoveredCall" /\ Answers # <<>>
                      /\ Last(Last(disk)).body.kind = "LeaseAcquired")
    /\ Fsync([kind |-> "ToolResult", call |-> 1,
              interrupted |-> Last(Last(disk)).body.kind = "LeaseAcquired"], 128)
    /\ UNCHANGED <<writers, status>>

Release ==
    /\ Running /\ ~draft /\ ~Unanswered
    /\ Fsync([kind |-> "LeaseReleased", generation |-> gen], 128)
    /\ writers' = {} /\ status' = "released"

Crash(reason) ==
    /\ Running
    /\ status' = reason /\ writers' = {} /\ draft' = FALSE
    \* The client can lose its buffer while the server still holds an RPC.
    /\ queued' = IF draft /\ gen < MaxGen THEN queued \cup {gen} ELSE queued
    /\ disk' = IF reason = "power" /\ Mutant = "M_JA_LoseSyncedTurn" /\
                  Last(Last(disk)).body.kind = "TxBatch"
               THEN [disk EXCEPT ![gen] = SubSeq(@, 1, Len(@) - 1)] ELSE disk
    /\ UNCHANGED <<leases, synced, blobs>>
ProcessCrash == Crash("crash")
PowerLoss == Crash("power")

Next ==
    \/ \E host \in Hosts, override \in BOOLEAN : Acquire(host, override)
    \/ Contend \/ DelayedWrite
    \/ Prepare \/ Commit \/ Answer \/ BranchHeadMoved \/ Release
    \/ ProcessCrash \/ PowerLoss
    \/ gen = MaxGen /\ ~Running /\ queued = {} /\ UNCHANGED vars

SingleWriter == IF Running THEN writers = {owner} ELSE writers = {}
LeaseAdmission ==
    \A i \in 2..gen :
        LET l == leases[i]
        IN l.prior = "released" \/
           (IF leases[i-1].holder.host = l.holder.host
            THEN l.prior \in {"crash", "power"} ELSE l.override)

SealedGenerationBoundaryExcludesLateWrites ==
    LET s == Scan(disk)
    IN /\ Bodies(s) = synced
       /\ \A i \in DOMAIN s : s[i].seq = i
DamagedSealRejected ==
    \A g \in 2..gen :
        /\ Scan([disk EXCEPT ![g][1].body.prev_end_crc32c = @ + 1]) = <<>>
        /\ Scan([disk EXCEPT ![g][1].body.prev_end_seq = @ + 1]) = <<>>
        /\ Scan([disk EXCEPT ![g][1].body.prev_gen = 0]) = <<>>
SegmentRollPreservesHashChain ==
    \A g \in DOMAIN disk : \A i \in DOMAIN disk[g] :
        LET f == disk[g][i]
        IN /\ f.gen = g /\ f.used <= SegmentLimit
           /\ IF i = 1 THEN f.seg = 1 /\ f.used = f.bytes
              ELSE LET prev == disk[g][i-1]
                   IN /\ f.seq = prev.seq + 1
                      /\ IF prev.used + f.bytes <= SegmentLimit
                         THEN f.seg = prev.seg /\ f.used = prev.used + f.bytes
                         ELSE /\ f.seg = prev.seg + 1 /\ f.used = f.bytes
                              /\ f.prev_seg_end_crc32c = prev.crc32c

SingleFrameTxBatch ==
    \A i \in DOMAIN Entries :
        Entries[i].records = <<"TurnCommitted", "TurnClosed">>
UniformCasSpill ==
    \A i \in DOMAIN Entries :
        LET e == Entries[i]
        IN /\ e.refs \subseteq blobs /\ e.refs = {p \in Payloads : p.bytes > InlineLimit}
           /\ e.inline = {p \in Payloads : p.bytes <= InlineLimit}
TreeBranchHeadValidAfterRewind ==
    \A i \in DOMAIN synced :
        LET e == synced[i]
            prefix == SubSeq(synced, 1, i-1)
            n == Len(OfKind(prefix, "TxBatch"))
        IN /\ e.kind = "BranchHeadMoved" => e.leaf_entry_id \in 0..n
           /\ e.kind = "TxBatch" =>
                e.entry_id = n + 1 /\ e.parent_entry_id = Leaf(prefix)
UnansweredCallRecoveredOnce ==
    /\ Len(Answers) <= 1
    /\ Len(Entries) > 1 => Len(Answers) = 1
=============================================================================
