-------------------------- MODULE JournalAtomicity --------------------------
EXTENDS Naturals, Sequences

CONSTANT Mutant
MaxGen == 3
SegmentLimit == 16 * 1024 * 1024
InlineLimit == 16 * 1024
Hosts == {"a", "b"}
Process(h, boot, start) ==
    [host |-> h, BootId |-> boot, pid |-> 7, pgid |-> 3, start_time |-> start]
Last(s) == s[Len(s)]
Members(s) == {s[i] : i \in DOMAIN s}
OfKind(s, k) == SelectSeq(s, LAMBDA r : r.kind = k)

\* The two workloads share the same disk, lease protocol and reader.
VARIABLES workload, leases, writers, status, fenced, disk, synced, draft, queued, blobs
vars == <<workload, leases, writers, status, fenced, disk, synced, draft, queued, blobs>>
Handover == workload = "handover"
gen == Len(leases)
owner == leases[gen].holder
Running == status = "running"
Init ==
    /\ workload \in {"handover", "recovery"}
    /\ leases = <<>> /\ writers = {} /\ status = "new" /\ fenced = {}
    /\ disk = <<>> /\ synced = <<>> /\ draft = FALSE
    /\ queued = {} /\ blobs = {}

\* PID reuse and reboot are only observable to a local process probe.
Probe == CASE status = "crash" -> [owner EXCEPT !.start_time = @ + 1]
           [] status = "power" -> [owner EXCEPT !.BootId = @ + 1]
           [] OTHER -> owner

V2 == IF Mutant = "M_JA_SharedRoot" THEN "sessions" ELSE "sessions-v2"
LegacySessionIsolation ==
    LET before == [r \in {"sessions", "sessions-v2"} |->
                   [transcript |-> IF r = "sessions" THEN "legacy" ELSE "", journal |-> <<>>]]
        fork == [before EXCEPT ![V2] = [before["sessions"] EXCEPT !.journal = disk]]
        rewrite == [fork EXCEPT !["sessions"].transcript = "v1 write"]
    IN /\ fork["sessions"] = before["sessions"]
       /\ disk # <<>> => rewrite[V2].journal = disk /\ rewrite[V2].transcript = "legacy"

\* CRC32C stands for the checksum of the exact JSON bytes. The first
\* segment starts near capacity so even a short history exercises rotation.
NonDriver == {"SignalDelivered", "StepCancelRequested"}
CRC(g, seq) == 100 * g + seq
Frame(s, g, seq0, band0, body, bytes) ==
    LET first == s = <<>>
        roll == IF first THEN FALSE ELSE Last(s).used + bytes > SegmentLimit
        seq == IF first THEN seq0 + 1 ELSE Last(s).seq + 1
        oob == body.kind \in NonDriver \/
               (Mutant = "M_JA_DriverOutOfBand" /\ body.kind = "TxBatch")
        band == IF first THEN band0 ELSE Last(s).in_band_seq
    IN [gen |-> g, writer_uuid |-> leases[g].uuid,
        seq |-> seq, in_band_seq |-> IF oob THEN band ELSE band + 1,
        out_of_band |-> oob, crc32c |-> CRC(g, seq), body |-> body,
        bytes |-> bytes,
        seg |-> IF first THEN 1 ELSE Last(s).seg + (IF roll THEN 1 ELSE 0),
        used |-> IF first \/ roll THEN bytes ELSE Last(s).used + bytes,
        prev_seg_end_crc32c |->
            IF roll /\ Mutant # "M_JA_BreakSegmentLink" THEN Last(s).crc32c ELSE 0]

None == [k \in {} |-> k]
SegmentCutRef(f) ==
    [prev_gen |-> f.gen, prev_writer_uuid |-> f.writer_uuid,
     accepted_through_seq |-> f.seq, accepted_through_in_band_seq |-> f.in_band_seq,
     accepted_tail_crc32c |-> f.crc32c]
Header(g, cut) ==
    LET first == DOMAIN cut = {}
    IN Frame(<<>>, g, IF first THEN 0 ELSE cut.accepted_through_seq,
             IF first THEN 0 ELSE cut.accepted_through_in_band_seq,
             [kind |-> "LeaseAcquired", generation |-> g, cut |-> cut], SegmentLimit - 512)

\* A failed reservation holder is fenced before takeover. A complete
\* header, even one without any payload, is never evidence of a gap.
Gap(d, p, g) ==
    /\ p < g
    /\ \A i \in (p+1)..(g-1) :
        (i \in fenced /\ d[i] = <<>>) \/ Mutant = "M_JA_SkipValidHeader"
    /\ ~(Mutant = "M_JA_RequireContiguous" /\ 0 < p /\ p+1 < g)

\* Walk backwards, collecting physical prefix lengths. A bad link rejects
\* the entire chain. Never decode past the accepted end of a predecessor.
RECURSIVE Bounds(_, _, _)
Bounds(d, g, count) ==
    LET f == d[g][1]
        c == f.body.cut
        link == [generation |-> g, limit |-> count]
        valid == \A i \in 1..count :
                    LET item == d[g][i]
                    IN /\ item.writer_uuid = leases[g].uuid \/ Mutant = "M_JA_IgnoreFileUUID"
                       /\ item.crc32c = CRC(g, item.seq) \/ Mutant = "M_JA_IgnoreFrameCRC"
    IN IF f.body.kind # "LeaseAcquired" \/ ~valid THEN <<>>
       ELSE IF DOMAIN c = {} THEN
           IF Gap(d, 0, g) /\ f.seq = 1 /\ f.in_band_seq = 1 THEN <<link>> ELSE <<>>
       ELSE LET p == c.prev_gen
            IN IF p \notin 1..(g-1) \/ ~Gap(d, p, g) \/ d[p] = <<>> THEN <<>>
               ELSE LET n == c.accepted_through_seq + 1 - d[p][1].seq
                    IN IF n \notin DOMAIN d[p] THEN <<>>
                       ELSE LET t == d[p][n]
                                prefix == Bounds(d, p, n)
                            IN IF t.seq # c.accepted_through_seq \/ f.seq # t.seq + 1 \/
                                  f.in_band_seq # t.in_band_seq + 1 \/
                                  (c.prev_writer_uuid # leases[p].uuid /\
                                   Mutant # "M_JA_IgnoreWriterUUID") \/
                                  (t.in_band_seq # c.accepted_through_in_band_seq /\
                                   Mutant # "M_JA_IgnoreInBandCut") \/
                                  (t.crc32c # c.accepted_tail_crc32c /\
                                   Mutant # "M_JA_IgnoreSealCRC") \/ prefix = <<>>
                               THEN <<>> ELSE Append(prefix, link)

RECURSIVE Fold(_, _)
Fold(d, b) ==
    IF b = <<>> THEN <<>>
    ELSE LET s == d[b[1].generation]
             kind == Last(s).body.kind
             n == IF (Mutant = "M_JA_DelayedOldSegmentFrameAccepted" /\ kind = "TxBatch") \/
                     (Mutant = "M_JA_LateSignal" /\ kind \in NonDriver) \/
                     (Mutant = "M_JA_LateDriver" /\ kind = "StepSettled")
                  THEN Len(s) ELSE b[1].limit
         IN SubSeq(s, 1, n) \o Fold(d, Tail(b))
Published(d) == {i \in DOMAIN d : d[i] # <<>>}
Scan(d) ==
    IF Published(d) = {} THEN <<>>
    ELSE LET g == CHOOSE i \in Published(d) : \A j \in Published(d) : j <= i
         IN Fold(d, Bounds(d, g, Len(d[g])))

\* O_CREAT|O_EXCL on lease.{g}.json reserves a UUID but grants no append
\* rights. The next reservation may observe an empty or torn predecessor.
Reserve(host, override) ==
    /\ gen < MaxGen /\ status # "reserved"
    /\ (gen # 0 /\ Handover) \/ host = "a"
    /\ IF gen = 0 \/ status = "released" THEN ~override
       ELSE IF host = owner.host THEN
           ~override /\ (Probe # owner \/ Mutant = "M_JA_IgnoreProcessScope")
       ELSE override \/ Mutant = "M_JA_StealRemoteLease"
    /\ LET holder == IF status \in {"power", "crash"} /\ host = owner.host
                     THEN Probe ELSE Process(host, 1, gen + 1)
           lease == [holder |-> holder, override |-> override, prior |-> status,
                     uuid |-> <<"u1", "u2", "u3">>[gen+1]]
       IN /\ leases' = Append(leases, lease) /\ writers' = {holder}
          /\ status' = "reserved" /\ disk' = Append(disk, <<>>)
    /\ queued' = IF draft THEN queued \cup {gen} ELSE queued
    /\ draft' = FALSE /\ UNCHANGED <<workload, fenced, synced, blobs>>

Publish ==
    /\ status = "reserved"
    /\ LET tail == Scan(disk)
           cut == IF tail = <<>> THEN None ELSE SegmentCutRef(Last(tail))
           f == Header(gen, cut)
       IN /\ tail # <<>> \/ Published(disk) = {}
          /\ disk' = [disk EXCEPT ![gen] = <<f>>] /\ synced' = Append(synced, f.body)
    /\ status' = "running"
    /\ UNCHANGED <<workload, leases, writers, fenced, draft, queued, blobs>>

Contend ==
    /\ status = "reserved"
    /\ \E h \in Hosts \ {owner.host} :
         writers' = IF Mutant = "M_JA_NonExclusiveCreate"
                    THEN writers \cup {Process(h, 1, gen + 1)} ELSE writers
    /\ UNCHANGED <<workload, leases, status, fenced, disk, synced, draft, queued, blobs>>

\* A buffered turn or signal may arrive at the old inode after the seal.
Deliver(g) ==
    /\ g \in queued /\ g < gen /\ disk[gen] # <<>>
    /\ LET s == disk[g]
           tx == [kind |-> "TxBatch", entry_id |-> 99]
           signal == [kind |-> "SignalDelivered"]
           t == Append(s, Frame(s, g, 0, 0, tx, 256))
           late == Frame(s, g, 0, 0, [kind |-> "StepSettled"], 128)
       IN disk' \in {[disk EXCEPT ![g] = t],
                     [disk EXCEPT ![g] = Append(s, late)],
                     [disk EXCEPT ![g] = Append(s, Frame(s, g, 0, 0, signal, 128))],
                     [disk EXCEPT ![g] = Append(t, [Frame(t, g, 0, 0, signal, 128)
                                                    EXCEPT !.crc32c = 0])]}
    /\ queued' = queued \ {g}
    /\ UNCHANGED <<workload, leases, writers, status, fenced, synced, draft, blobs>>

\* Acknowledgements are independent of physical delivery. Entries retain
\* two tree fields. Their payload owns its binding, calls, loads and overlays.
Entries(s) == OfKind(s, "TxBatch")
Leaf(s) ==
    LET path == SelectSeq(s, LAMBDA r : r.kind \in {"TxBatch", "BranchHeadMoved"})
    IN IF path = <<>> THEN 0
       ELSE IF Last(path).kind = "BranchHeadMoved" THEN Last(path).leaf_entry_id
       ELSE Last(path).entry_id
RECURSIVE Ancestors(_, _)
Ancestors(es, i) ==
    IF i = 0 THEN {} ELSE {i} \cup Ancestors(es, es[i].parent_entry_id)
Active(s) == Ancestors(Entries(s), Leaf(s))
Call(i, j) == [entry |-> i, ordinal |-> j]
Calls(s) == UNION {Entries(s)[i].calls : i \in Active(s)}
Results(s) == Members(OfKind(s, "ToolResult"))
Pending(s) == Calls(s) \ {r.call : r \in Results(s)}
Binding(i) == IF i = 2 THEN [model |-> "b", effort |-> "low"]
              ELSE [model |-> "a", effort |-> "high"]

Payloads == [kind : {"binary", "text"}, bytes : {InlineLimit, InlineLimit + 1}]
Spill(p) == p.bytes > InlineLimit \/ (Mutant = "M_JA_SpillAtLimit" /\ p.bytes = InlineLimit)
Refs == {p \in Payloads : Spill(p)}
Prepare ==
    /\ Running /\ ~draft
    /\ Pending(synced) = {} \/
        (Mutant = "M_JA_ForgetPendingAfterSecondCrash" /\ gen = 3 /\
         Len(OfKind(synced, "LeaseAcquired")) = 3 /\ Len(OfKind(synced, "ToolResult")) = 1 /\
         Entries(synced)[1].generation = 1 /\ Last(OfKind(synced, "ToolResult")).interrupted /\
         Last(synced).kind = "LeaseAcquired")
    /\ Len(Entries(synced)) < (IF Handover THEN 1 ELSE 3)
    /\ blobs' = IF Mutant = "M_JA_PublishBeforeBlobFsync" THEN blobs ELSE blobs \cup Refs
    /\ draft' = TRUE
    /\ UNCHANGED <<workload, leases, writers, status, fenced, disk, synced, queued>>

Fsync(body, bytes) ==
    /\ owner \in writers
    /\ disk' = [disk EXCEPT ![gen] = Append(@, Frame(@, gen, 0, 0, body, bytes))]
    /\ synced' = Append(synced, body) /\ draft' = FALSE
    /\ UNCHANGED <<workload, leases, fenced, queued, blobs>>

Commit ==
    /\ Running /\ draft
    /\ LET i == Len(Entries(synced)) + 1
           e == [kind |-> "TxBatch", entry_id |-> i,
                 parent_entry_id |-> IF Mutant = "M_JA_IgnoreRewind" THEN i-1 ELSE Leaf(synced),
                 binding |-> IF Mutant = "M_JA_InheritBinding" THEN Binding(1) ELSE Binding(i),
                 generation |-> gen,
                 calls |-> IF Handover THEN {} ELSE {Call(i, j-1) : j \in 1..(3-i)},
                 loads |-> {i}, overlays |-> {i},
                 refs |-> Refs, inline |-> Payloads \ Refs,
                 records |-> IF Mutant = "M_JA_PartialTxBatch" THEN <<"TurnCommitted">>
                             ELSE <<"TurnCommitted", "TurnClosed">>]
       IN Fsync(e, 2 * InlineLimit + 256)
    /\ UNCHANGED <<writers, status>>

Signal ==
    /\ Handover /\ Running /\ ~draft
    /\ \A tag \in NonDriver : OfKind(synced, tag) = <<>>
    /\ \E tag \in NonDriver : Fsync([kind |-> tag], 128)
    /\ UNCHANGED <<writers, status>>

BranchHeadMoved ==
    /\ ~Handover /\ Running /\ ~draft /\ Len(OfKind(synced, "BranchHeadMoved")) < 2
    /\ Pending(synced) = {} \/ Mutant = "M_JA_RewindPending"
    /\ \E id \in (0..Len(Entries(synced))) \ {Leaf(synced)} :
         Fsync([kind |-> "BranchHeadMoved", leaf_entry_id |-> id], 128)
    /\ UNCHANGED <<writers, status>>

\* Either ordinal can close first. On resume each still-pending call
\* receives an interrupted result without repeating the side effect.
Answer ==
    /\ ~Handover /\ Running /\ ~draft
    /\ LET duplicate == IF Mutant = "M_JA_DuplicateRecoveredCall" /\
                            Last(Last(disk)).body.kind = "LeaseAcquired"
                        THEN {r.call : r \in Results(synced)} ELSE {}
           orphan == IF Mutant = "M_JA_OrphanResult" THEN {Call(1, 3)} ELSE {}
       IN \E c \in Pending(synced) \cup duplicate \cup orphan :
            LET resumed == c.entry \in DOMAIN Entries(synced) /\
                           Entries(synced)[c.entry].generation # gen
            IN Fsync([kind |-> "ToolResult", call |-> c,
                      interrupted |-> resumed /\ Mutant # "M_JA_RerunSideEffect"], 128)
    /\ UNCHANGED <<writers, status>>

Release ==
    /\ Running /\ ~draft /\ Pending(synced) = {} /\ (Handover \/ gen = MaxGen)
    /\ Fsync([kind |-> "LeaseReleased", generation |-> gen], 128)
    /\ writers' = {} /\ status' = "released"

Crash(reason) ==
    /\ Running \/ status = "reserved"
    /\ Handover \/ reason = "crash"
    /\ status' = reason /\ writers' = {} /\ draft' = FALSE
    /\ fenced' = IF status = "reserved" THEN fenced \cup {gen} ELSE fenced
    /\ queued' = IF Handover /\ draft /\ gen < MaxGen THEN queued \cup {gen} ELSE queued
    /\ disk' = IF reason = "power" /\ Running /\ Mutant = "M_JA_LoseSyncedTurn" /\
                  Last(Last(disk)).body.kind = "TxBatch"
               THEN [disk EXCEPT ![gen] = SubSeq(@, 1, Len(@) - 1)] ELSE disk
    /\ UNCHANGED <<workload, leases, synced, blobs>>
ProcessCrash == Crash("crash")
PowerLoss == Crash("power")

DelayedWrite == \E g \in queued : Deliver(g)
Next ==
    \/ \E host \in Hosts, override \in BOOLEAN : Reserve(host, override)
    \/ Publish \/ Contend \/ DelayedWrite
    \/ Prepare \/ Commit \/ Signal \/ Answer \/ BranchHeadMoved \/ Release
    \/ ProcessCrash \/ PowerLoss
    \/ gen = MaxGen /\ ~Running /\ status # "reserved" /\ UNCHANGED vars

SingleWriter == IF Running \/ status = "reserved" THEN writers = {owner} ELSE writers = {}
LeaseAdmission ==
    \A i \in 2..gen :
        LET l == leases[i]
        IN l.prior = "released" \/
           (IF leases[i-1].holder.host = l.holder.host
            THEN l.prior \in {"crash", "power"} ELSE l.override)

SealedGenerationBoundaryExcludesLateWrites ==
    LET s == Scan(disk)
    IN /\ [i \in DOMAIN s |-> s[i].body] = synced
       /\ \A i \in DOMAIN s : s[i].seq = i

\* A 1 -> 3 cut must work after reservation 2 failed. The identical cut
\* must fail if a complete header 2 exists or a torn header later completes.
EmptyIntermediateLeaseGen ==
    {1, 3} \subseteq Published(disk) =>
        LET c == disk[3][1].body.cut
            f == Header(3, SegmentCutRef(Last(disk[1])))
            skipped == [disk EXCEPT ![3] = <<f>>]
            late == Header(2, f.body.cut)
        IN IF disk[2] = <<>> THEN
             /\ 2 \in fenced /\ DOMAIN c # {} /\ c.prev_gen = 1 /\ Scan(disk) # <<>>
             /\ Scan([skipped EXCEPT ![2] = <<late>>]) = <<>>
           ELSE /\ DOMAIN c # {} /\ c.prev_gen = 2 /\ Scan(skipped) = <<>>

DamagedSealRejected ==
    (Running /\ Len(disk[gen]) = 1 /\ DOMAIN disk[gen][1].body.cut # {}) =>
        /\ Scan([disk EXCEPT ![gen][1].body.cut.accepted_tail_crc32c = @ + 1]) = <<>>
        /\ Scan([disk EXCEPT ![gen][1].body.cut.accepted_through_seq = @ + 1]) = <<>>
        /\ Scan([disk EXCEPT ![gen][1].body.cut.accepted_through_in_band_seq = @ + 1]) = <<>>
        /\ Scan([disk EXCEPT ![gen][1].body.cut.prev_writer_uuid = "foreign"]) = <<>>
        /\ Scan([disk EXCEPT ![gen][1].body.cut.prev_gen = 0]) = <<>>
        /\ Scan([disk EXCEPT ![gen][1].writer_uuid = "foreign"]) = <<>>
        /\ Scan([disk EXCEPT ![gen] = <<Header(gen, None)>>]) = <<>>
        /\ LET p == disk[gen][1].body.cut.prev_gen
           IN Scan([disk EXCEPT ![p][1].crc32c = 0]) = <<>>

DriverTransitionsInBand ==
    \A g \in DOMAIN disk : \A i \in DOMAIN disk[g] :
        LET f == disk[g][i]
            before == IF i > 1 THEN disk[g][i-1].in_band_seq
                      ELSE IF DOMAIN f.body.cut = {} THEN 0
                      ELSE f.body.cut.accepted_through_in_band_seq
        IN /\ f.out_of_band => f.body.kind \in NonDriver
           /\ f.in_band_seq = IF f.out_of_band THEN before ELSE before + 1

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
    \A e \in Members(Entries(synced)) : e.records = <<"TurnCommitted", "TurnClosed">>
UniformCasSpill ==
    \A e \in Members(Entries(synced)) :
        /\ e.refs \subseteq blobs /\ e.refs = {p \in Payloads : p.bytes > InlineLimit}
        /\ e.inline = {p \in Payloads : p.bytes <= InlineLimit}

\* Check each acknowledged event when it becomes the last one. Later
\* actions can only append to synced.
TreeBranchHeadValidAfterRewind ==
    synced # <<>> =>
        LET e == Last(synced)
            prefix == SubSeq(synced, 1, Len(synced)-1)
            n == Len(Entries(prefix))
        IN /\ e.kind = "BranchHeadMoved" => e.leaf_entry_id \in 0..n
           /\ e.kind = "TxBatch" =>
                e.entry_id = n + 1 /\ e.parent_entry_id = Leaf(prefix) /\ e.binding = Binding(n+1)

ActiveBranchOwnership ==
    ~Handover =>
        LET es == Entries(synced)
            active == Active(synced)
            visible == IF Mutant = "M_JA_LeakBranchState" THEN DOMAIN es ELSE active
            answers == {r \in Results(synced) : r.call.entry \in visible}
        IN /\ UNION {es[i].loads : i \in visible} = active
           /\ UNION {es[i].overlays : i \in visible} = active
           /\ {r.call : r \in answers} = Calls(synced) \ Pending(synced)

UnansweredCallRecoveredOnce ==
    ~Handover /\ synced # <<>> =>
        LET e == Last(synced)
            prefix == SubSeq(synced, 1, Len(synced)-1)
        IN /\ draft => Pending(synced) = {}
           /\ e.kind \in {"TxBatch", "BranchHeadMoved", "LeaseReleased"} => Pending(prefix) = {}
           /\ e.kind = "ToolResult" =>
               /\ e.call \in Pending(prefix)
               /\ e.interrupted = (Entries(prefix)[e.call.entry].generation #
                                    Last(OfKind(prefix, "LeaseAcquired")).generation)
=============================================================================
