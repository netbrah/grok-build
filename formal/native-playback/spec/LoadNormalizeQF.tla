--------------------------- MODULE LoadNormalizeQF -------------------------
(* kp-wedge #51 @af20dcb5, the normalization RED (904ceaba durable_tests.rs): load normalizes a
   resumed file (read_chat_history_sync -> parse_chat_history_lines, jsonl/mod.rs:1092-1200:
   legacy inline reasoning -> a sibling item, btc upgrade, skipped / dropped discovery / stripped
   lines), disk is not rewritten. Every rewrite's `before` is memory's canonical encoding
   (history_jsonl, persistence.rs:410-417; NativeHistoryRewrite::new :370-377), checked by bytes
   (persist_native_rewrite_and_ack, jsonl:2299-2313): the guarded plain replace (:2314-2366) and
   the compound read_before (:2385), whose commit binds before.raw_digest; recovery
   (s3_recover_selected :4043-) compares the chat bytes with that digest.
   Disk chat file (abstract bytes): "Lc" canonical L | "Lr" legacy L (load is lossless: L) |
   "Xr" L plus a line the loader drops (load = L, lossy: a newer or corrupt line) | "D" a valid
   divergent history (load = D) | "Rc" | "Cc" canonical R / C. Rewrites: the spawn install L -> R
   (904ceaba), then a compaction R -> C. AUTH0: none (guarded plain) | head (non-compound
   checkpoint: B_anchor compound, cc3546d9) | cmp.
   OPT: "bytes" (af20dcb5) | "a_plain" (guarded plain compares load(disk) with before, compound
   unchanged) | "a_guard" (both before checks by items, the commit still binds
   digest(history_jsonl(before)) and recovery compares bytes) | "a_full" (items in recovery too) |
   "a_lossless" (a_full, refused when load dropped anything) | "b_open" (rewrite a lossless
   legacy file to canonical on load, only with no compound authority and no pending commit) |
   "b_open_any" (rewrite any normalized file on load, before recovery, any authority) | "c_raw"
   (CAS on the raw bytes load actually read: `before` carries the loaded raw fingerprint, the
   compound binds it, recovery compares it) | "c_raw_lossless" (c_raw, refused when load dropped
   a line) *)
(* LoadNormalizeQ (ef8ae584a, 2367d202): LoadNormalize plus the c_raw quarantine as shipped.
   OPT "c_raw_q" = c_raw where a lossy load first makes the raw bytes durable in a quarantine
   copy (durable_quarantine, jsonl/mod.rs:3728-3749, called from read_chat_history_sync
   :1194-1206) and the load pins them only when that worked (:1235-1237); without the pin
   `before` is canonical and every rewrite is refused. durable_quarantine: an existing
   `.jsonl.corrupt` with other bytes is kept and the copy goes to `.jsonl.corrupt.<digest16>`;
   an existing target with other bytes is an error (:3737-3740); a new target is create_new +
   write_all + fsync (:3743-3748), so a crash before the fsync can leave it torn.
   qa / qb: `.jsonl.corrupt` / `.jsonl.corrupt.<digest16>` in "none" | "other" (an older
   quarantine of other bytes) | "torn" | "ok" (the bytes the lossy load read). QPRE: qa starts
   "other". QTMP: the fix (write a temp copy, fsync, rename), a crash never leaves a torn target.
   Every other OPT is LoadNormalize's, unchanged (qa, qb, qd stay constant). *)
(* LoadNormalizeQF (#51 5b3d0d73b, 8fd42146): durable_quarantine as now shipped
   (jsonl/mod.rs:3835-3869). QFIX: the copy goes through a staging file (create+truncate,
   write_all, fsync, rename, dir fsync), so a crash leaves at most a staging leftover and never a
   torn target; a regular target with other bytes is replaced; a non-regular target refuses.
   QINIT: the quarantine names before the first load: "none" | "other" (an older quarantine of
   other bytes at .corrupt) | "torn_a" (an old-shape torn .corrupt) | "torn_b" (an older
   .corrupt plus an old-shape torn digest copy) | "nonreg_b" (an older .corrupt plus a symlink
   or directory under the digest name, a foreign act). QPRE is unused here (QINIT replaces it). *)
EXTENDS Naturals

CONSTANTS OPT, START, AUTH0, EXT, MaxCrash, QPRE, QTMP, QFIX, QINIT

VARIABLES disk, auth, pend, pb, pbm, pimg, mem, seen, ph, crash, ext, unav,
          lost, dropq, badrec, ugc, qa, qb, qd

qv == <<qa, qb, qd>>
vars == <<disk, auth, pend, pb, pbm, pimg, mem, seen, ph, crash, ext, unav, lost, dropq, badrec, ugc, qv>>

Load(d) == CASE d \in {"Lc", "Lr", "Xr"} -> "L" [] d = "D" -> "D" [] d = "Rc" -> "R" [] d = "Cc" -> "C"
Enc(m) == CASE m = "L" -> "Lc" [] m = "R" -> "Rc" [] m = "C" -> "Cc" [] OTHER -> "D"
Tgt(m) == IF m = "L" THEN "R" ELSE "C"
Lossy(d) == d = "Xr"

\* the read_before check of the plain path / the compound path, current disk vs memory
PlainOK(d) == CASE OPT \in {"a_plain", "a_guard", "a_full"} -> Load(d) = mem
                [] OPT = "a_lossless" -> Load(d) = mem /\ ~Lossy(d)
                [] OPT \in {"c_raw", "c_raw_q"} -> d = seen
                [] OPT = "c_raw_lossless" -> d = seen /\ ~Lossy(d)
                [] OTHER -> d = Enc(mem)
CmpOK(d) == CASE OPT \in {"a_guard", "a_full"} -> Load(d) = mem
              [] OPT = "a_lossless" -> Load(d) = mem /\ ~Lossy(d)
              [] OPT \in {"c_raw", "c_raw_q"} -> d = seen
              [] OPT = "c_raw_lossless" -> d = seen /\ ~Lossy(d)
              [] OTHER -> d = Enc(mem)
\* recovery: is the chat file still the commit's `before`?
RecBefore(d) == CASE OPT = "a_full" -> Load(d) = pbm
                  [] OPT = "a_lossless" -> Load(d) = pbm /\ ~Lossy(d)
                  [] OTHER -> d = pb
\* a write over bytes memory never read (a foreign write after the load)
Clobber(d) == d # seen
\* a write over a line the loader dropped at open (quarantined in .jsonl.corrupt)
QHolds == qa = "ok" \/ qb = "ok"
DropQ(d) == Lossy(d) /\ d = seen /\ ~(OPT = "c_raw_q" /\ QHolds)

TypeOK == disk \in {"Lc", "Lr", "Xr", "D", "Rc", "Cc"} /\ auth \in {"none", "head", "cmp"}
          /\ ph \in {"open", "rec", "load", "idle", "mat"} /\ mem \in {"none", "L", "R", "C", "D"}

Init == disk = START /\ auth = AUTH0 /\ pend = FALSE /\ pb = "none" /\ pbm = "none" /\ pimg = "none"
        /\ mem = "none" /\ seen = "none" /\ ph = "open" /\ crash = 0 /\ ext = 0 /\ unav = FALSE
        /\ lost = FALSE /\ dropq = FALSE /\ badrec = FALSE /\ ugc = FALSE
        /\ qa = (CASE QINIT \in {"other", "torn_b", "nonreg_b"} -> "other" [] QINIT = "torn_a" -> "torn" [] OTHER -> "none")
        /\ qb = (CASE QINIT = "torn_b" -> "torn" [] QINIT = "nonreg_b" -> "nonreg" [] OTHER -> "none") /\ qd = TRUE

OpenRw == CASE OPT = "b_open" -> disk = "Lr" /\ auth # "cmp" /\ ~pend
            [] OPT = "b_open_any" -> disk \in {"Lr", "Xr"}
            [] OTHER -> FALSE
Open == ph = "open" /\ ph' = "rec"
        /\ (IF OpenRw THEN disk' = "Lc" /\ ugc' = (ugc \/ auth = "cmp" \/ pend)
                          /\ dropq' = (dropq \/ Lossy(disk))
            ELSE UNCHANGED <<disk, ugc, dropq>>)
        /\ UNCHANGED <<auth, pend, pb, pbm, pimg, mem, seen, crash, ext, unav, lost, badrec>>
        /\ UNCHANGED qv

Rec == ph = "rec" /\
       IF ~pend THEN ph' = "load" /\ UNCHANGED <<disk, pend, badrec, unav>>
       ELSE IF RecBefore(disk) THEN disk' = Enc(pimg) /\ pend' = FALSE /\ ph' = "load" /\ UNCHANGED <<badrec, unav>>
       ELSE IF disk = Enc(pimg) THEN pend' = FALSE /\ ph' = "load" /\ UNCHANGED <<disk, badrec, unav>>
       ELSE badrec' = TRUE /\ unav' = TRUE /\ ph' = "idle" /\ UNCHANGED <<disk, pend>>
Rec2 == Rec /\ UNCHANGED <<auth, pb, pbm, pimg, mem, seen, crash, ext, lost, dropq, ugc>> /\ UNCHANGED qv

LoadA0 == ph = "load" /\ mem' = Load(disk) /\ seen' = disk /\ ph' = "idle"
          /\ UNCHANGED <<disk, auth, pend, pb, pbm, pimg, crash, ext, unav, lost, dropq, badrec, ugc>>
\* durable_quarantine's target: `.corrupt` unless it holds other bytes, then the digest name
QTarget == IF qa \in {"none", "ok"} THEN "a" ELSE "b"
QFile == IF QTarget = "a" THEN qa ELSE qb
LoadA == IF OPT = "c_raw_q" /\ Lossy(disk)
         THEN \/ /\ LoadA0
                 /\ IF QFile = "none"
                      THEN /\ qd' = TRUE
                           /\ IF QTarget = "a" THEN qa' = "ok" /\ UNCHANGED qb ELSE qb' = "ok" /\ UNCHANGED qa
                      ELSE IF QFIX /\ QFile \in {"torn", "other"}
                      \* 8fd42146: a regular target with other bytes is replaced via staging + rename
                      THEN /\ qd' = TRUE
                           /\ IF QTarget = "a" THEN qa' = "ok" /\ UNCHANGED qb ELSE qb' = "ok" /\ UNCHANGED qa
                      ELSE /\ qd' = (QFile = "ok") /\ UNCHANGED <<qa, qb>>
              \* QFIX: a crash before the rename leaves only the staging file; the target is unchanged
              \/ /\ ph = "load" /\ QFIX /\ QFile # "ok" /\ crash < MaxCrash
                 /\ crash' = crash + 1 /\ ph' = "open" /\ mem' = "none"
                 /\ UNCHANGED <<qa, qb, qd, disk, auth, pend, pb, pbm, pimg, seen, ext, unav, lost, dropq, badrec, ugc>>
              \* a crash after create_new and before the fsync: a torn target (not with QTMP)
              \/ /\ ph = "load" /\ ~QTMP /\ ~QFIX /\ QFile = "none" /\ crash < MaxCrash
                 /\ crash' = crash + 1 /\ ph' = "open" /\ mem' = "none"
                 /\ IF QTarget = "a" THEN qa' = "torn" /\ UNCHANGED qb ELSE qb' = "torn" /\ UNCHANGED qa
                 /\ UNCHANGED <<qd, disk, auth, pend, pb, pbm, pimg, seen, ext, unav, lost, dropq, badrec, ugc>>
         ELSE LoadA0 /\ qd' = TRUE /\ UNCHANGED <<qa, qb>>

\* the spawn install (L -> R), then a compaction (R -> C); memory installs on the ack
\* without the pin (c_raw_q, a lossy load whose quarantine failed) `before` is canonical
QPinOK == OPT = "c_raw_q" /\ Lossy(seen) => qd
Write == ph = "idle" /\ ~unav /\ mem \in {"L", "R"} /\ QPinOK /\
         IF auth = "none"
         THEN PlainOK(disk) /\ disk' = Enc(Tgt(mem)) /\ mem' = Tgt(mem) /\ seen' = Enc(Tgt(mem))
              /\ lost' = (lost \/ Clobber(disk)) /\ dropq' = (dropq \/ DropQ(disk))
              /\ UNCHANGED <<auth, pend, pb, pbm, pimg, ph>>
         ELSE CmpOK(disk) /\ auth' = "cmp" /\ pend' = TRUE /\ pimg' = Tgt(mem) /\ pbm' = mem
              /\ pb' = (IF OPT \in {"c_raw", "c_raw_lossless", "c_raw_q"} THEN seen ELSE Enc(mem)) /\ ph' = "mat"
              /\ UNCHANGED <<disk, mem, seen, lost, dropq>>
Write2 == Write /\ UNCHANGED <<crash, ext, unav, badrec, ugc>> /\ UNCHANGED qv

\* the chat file is materialized behind the authority rename (under NativeDiskLocks)
Mat == ph = "mat" /\ disk' = Enc(pimg) /\ pend' = FALSE /\ mem' = pimg /\ seen' = Enc(pimg) /\ ph' = "idle"
       /\ lost' = (lost \/ Clobber(disk)) /\ dropq' = (dropq \/ DropQ(disk))
       /\ UNCHANGED <<auth, pb, pbm, pimg, crash, ext, unav, badrec, ugc>> /\ UNCHANGED qv

\* a foreign writer between the load and the rewrite: a line this loader drops, or a valid divergence
Ext == EXT /\ ext = 0 /\ ph = "idle" /\ mem = "L" /\ disk \in {"Lc", "Lr"} /\ ext' = 1
       /\ \E d \in {"Xr", "D"} : disk' = d
       /\ UNCHANGED <<auth, pend, pb, pbm, pimg, mem, seen, ph, crash, unav, lost, dropq, badrec, ugc>>
       /\ UNCHANGED qv

Crash == crash < MaxCrash /\ ph \in {"idle", "mat"} /\ crash' = crash + 1 /\ ph' = "open"
         /\ mem' = "none" /\ unav' = FALSE
         /\ UNCHANGED <<disk, auth, pend, pb, pbm, pimg, seen, ext, lost, dropq, badrec, ugc>>
         /\ UNCHANGED qv

Next == Open \/ Rec2 \/ LoadA \/ Write2 \/ Mat \/ Ext \/ Crash
Spec == Init /\ [][Next]_vars /\ WF_vars(Open) /\ WF_vars(Rec2) /\ WF_vars(LoadA)
        /\ WF_vars(Write2) /\ WF_vars(Mat)

NoClobber == ~lost
NoDropAtLoad == ~dropq
RecoverSound == ~badrec
NoUnguardedUnderCompound == ~ugc
MemChatAgree == (ph = "idle" /\ ~unav /\ ext = 0) => Load(disk) = mem
\* both rewrites land (the session keeps spawn and compaction)
RewritesLand == <>(mem = "C")
\* a rewrite never replaces lossy bytes that are not in a durable quarantine copy
NoDropUnquarantined == ~dropq
\* the quarantine never refuses forever unless a foreign act put a non-regular file under its name
QuarantineSettles == <>[](OPT = "c_raw_q" /\ Lossy(seen) /\ ph = "idle" => qd)
=============================================================================
