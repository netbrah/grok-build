---------------------------- MODULE StripRouteAck --------------------------
\* kp-wedge #51 follow-up (harness-lead: strip and switch projection are in scope). A sibling of
\* AnchorRoute with ROUTE = "el" (80b17007, unchanged at 43932f0a) and two more whole-file
\* writers: the model-bound / image strip ("S") and the switch projection ("W"). Both reach the
\* storage as replace_history_for_strip_and_ack (mutations.rs:144-152@494289bf, :145-153@43932f0a;
\* RewriteHistoryAcked actor/mod.rs:832-835@494289bf, :840-844@43932f0a) ->
\* PersistenceMsg::ReplaceChatHistoryForStripAndAck (session/persistence.rs:2339@494289bf,
\* :2354@43932f0a) -> strip_rewrite_gated -> replace_chat_history_for_strip (storage/mod.rs:1693@494289bf,
\* :1697@43932f0a) -> replace_chat_history_for_strip_sync_with (jsonl/mod.rs:82-155 both heads):
\* the history lock, a pre-strip backup, then the write; no authority.json test, no before check.
\* Memory takes the image and drops the c_raw pin before the write (mutations.rs:136-139@43932f0a).
\*
\* c_raw (43932f0a): RAW = the resumed chat file is a non-canonical encoding of what memory loaded;
\* memory carries the pin of those raw bytes, and every guarded write's before check (plain and
\* compound, before.raw_digest) needs disk bytes = pin.before(memory): BeforeOK.
\*
\* SMODE / WMODE per writer:
\*   "off"       the writer never runs
\*   "bypass"    today: memory first (image, pin dropped), unguarded write, may fail (WFAIL)
\*   "via_guard" memory first, the storage applies PLAIN and the before check
\*   "settle"    the writer is a rewrite intent: memory installs on the ack; first compound when
\*               memory's checkpoint is anchored and matches memory, else the guarded plain write
\* PLAIN (the plain predicate, for the settle and for via_guard writers):
\*   "el" (f0d39687), "stalehead" (formal's ruling: refuse under a legacy head iff its checkpoint
\*   still matches the chat file), "el_tight_stale", "anyauth" (refuse under any native authority)
\* ef8ae584a follow-up (harness-lead): StripRoute plus the in-actor settle wait and the pre-strip
\* backup. With ACKMODE = "atomic" and BACKUP = "none" every action is StripRoute's (regression).
\* Cites are at ef8ae584a. Commands: actor/mod.rs:780-817 (strips 780-800, RewriteHistoryAcked
\* 801-817 via settle_history_rewrite_acked, mutations.rs:388-405).
\* ACKMODE = "staged" splits a "settle" writer into the steps the code takes at ef8ae584a:
\*   SBegin    actor: handle_command settled the cancel ack (actor/mod.rs:339-341) and any waiting
\*             intent (settle_waiting_rewrite, mutations.rs:345-349); queue_strip_rewrite
\*             (mutations.rs:311-341) queues the intent, memory untouched; the reply waits (rep)
\*   PBackup   persistence worker (BACKUP = "settle", harness-lead's direction): the pre-strip
\*             backup made durable before the rewrite, first copy wins; a failure refuses
\*   PWrite    persistence worker: persist_native_rewrite_and_ack (jsonl/mod.rs:2297-, plain :2337-2405), first
\*             compound when anchored, else the guarded plain write (stalehead, before)
\*   SAck      actor: settle_native_rewrite installs on the ack (mutations.rs:413-574,
\*             install_rewritten_conversation :596-), reply_strip answers (mutations.rs:354-383)
\*   PTimeout  only with PDEP = "actor": a persistence step that needs the blocked actor never
\*             runs; both 5 s deadlines pass and the settle fails native closed (mutations.rs:542-566, :577-593)
\*   Abort     the caller drops its reply receiver; the settle runs on (handle.rs:703-721)
\* While the actor waits no other actor action runs (sph # "idle"); the environment, reopen and
\* crash still do.
EXTENDS Naturals

CONSTANTS PLAIN, SMODE, WMODE, BOOTFAIL, STALE, UNANCH, RAW, WFAIL, MaxRO, MaxCrash, MaxTry, MaxW,
          ACKMODE, BACKUP, BKFAIL, ABORT, PDEP, MaxBkF

VARIABLES ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, ph, tries, stl, ro, crash,
          newwedge, ug, lu, anch, cq, sn, wn, sap, wap,
          sph, sw, sres, rep, bk, bkc, bkf, wi, lie
base == <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, ph, tries, stl, ro, crash,
          newwedge, ug, lu, anch, cq, sn, wn, sap, wap>>
aux == <<sph, sw, sres, rep, bk, bkc, bkf, wi, lie>>
vars == <<base, aux>>

Hist == {"L", "L1", "R", "S", "W"}

Init == /\ ch = "L" /\ raw = RAW /\ ck = "L" /\ ak = "head" /\ g = 1 /\ mem = "L" /\ pin = RAW
        /\ mck = (IF BOOTFAIL THEN "none" ELSE "L")
        /\ mkind = (IF BOOTFAIL THEN "none" ELSE "head")
        /\ mg = (IF BOOTFAIL THEN 0 ELSE 1)
        /\ unav = (IF BOOTFAIL THEN "indet" ELSE "no")
        /\ ph = "idle" /\ tries = 0 /\ stl = FALSE /\ ro = 0 /\ crash = 0
        /\ newwedge = FALSE /\ ug = FALSE /\ lu = FALSE /\ anch = TRUE /\ cq = FALSE
        /\ sn = 0 /\ wn = 0 /\ sap = FALSE /\ wap = FALSE
        /\ sph = "idle" /\ sw = "-" /\ sres = "none" /\ rep = "none"
        /\ bk = "none" /\ bkc = "none" /\ bkf = 0 /\ wi = FALSE /\ lie = FALSE

\* c_raw: the guarded before check (chat = memory, and raw bytes only through the pin)
BeforeOK == ch = mem /\ (~raw \/ pin)
\* native_rewrites_are_compound under 80b17007; a = memory's checkpoint is anchored
CompRA(a) == \/ mkind = "cmp"
             \/ (mkind = "head" /\ mg > 0 /\ a /\ mck = mem)
CompOK == ck = ch /\ ck = mck /\ g = mg /\ ak = mkind /\ mck = mem /\ BeforeOK
PlainRefused ==
  CASE PLAIN = "el" -> ak = "cmp" \/ mkind = "none"
    [] PLAIN = "stalehead" -> ak = "cmp" \/ ck = ch
    [] PLAIN = "el_tight_stale" -> ak = "cmp" \/ ~((mkind # "none" /\ mck # mem)
                                                  \/ (mkind = "none" /\ unav = "stale"))
    [] PLAIN = "anyauth" -> TRUE
\* a plain write of h: flags a head that still described the chat, or a compound authority
PlainWrite(h) == /\ newwedge' = (newwedge \/ (ak = "head" /\ ck = ch))
                 /\ ug' = (ug \/ ak = "cmp")
                 /\ ch' = h /\ raw' = FALSE

Fails == IF WFAIL THEN BOOLEAN ELSE {FALSE}

Start == /\ sph = "idle" /\ UNCHANGED aux /\ ph = "idle" /\ mem # "R" /\ tries < MaxTry
         /\ ph' = "pend" /\ tries' = tries + 1 /\ anch' = TRUE
         /\ UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, stl, ro, crash,
                        newwedge, ug, lu, cq, sn, wn, sap, wap>>
CancelRewrite == /\ sph = "idle" /\ UNCHANGED aux /\ UNANCH /\ ~cq /\ ph = "idle" /\ mem # "R" /\ tries < MaxTry
                 /\ mkind = "head" /\ ak = "head" /\ mck = mem /\ ck = mck /\ g = mg
                 /\ cq' = TRUE /\ anch' = FALSE /\ g' = g + 1 /\ mg' = g + 1
                 /\ ph' = "pend" /\ tries' = tries + 1
                 /\ UNCHANGED <<ch, raw, ck, ak, mem, pin, mck, mkind, unav, stl, ro, crash,
                                newwedge, ug, lu, sn, wn, sap, wap>>

Settle ==
  /\ ph = "pend" /\ sph = "idle" /\ UNCHANGED aux
  /\ IF CompRA(anch)
       THEN IF CompOK
              THEN /\ ak' = "cmp" /\ g' = g + 1 /\ ck' = "R" /\ ph' = "mat"
                   /\ lu' = (lu \/ g # mg)
                   /\ UNCHANGED <<ch, raw, mem, pin, mck, mkind, mg, newwedge, ug>>
              ELSE /\ ph' = "idle"
                   /\ UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, newwedge, ug, lu>>
       ELSE IF ~PlainRefused /\ BeforeOK
              THEN /\ PlainWrite("R") /\ mem' = "R" /\ pin' = FALSE /\ ph' = "idle"
                   /\ UNCHANGED <<ck, ak, g, mck, mkind, mg, lu>>
              ELSE /\ ph' = "idle"
                   /\ UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, newwedge, ug, lu>>
  /\ UNCHANGED <<unav, tries, stl, ro, crash, anch, cq, sn, wn, sap, wap>>

Mat == /\ ph = "mat" /\ sph = "idle" /\ UNCHANGED aux /\ ch' = ck /\ raw' = FALSE /\ mem' = ck /\ pin' = FALSE /\ mck' = ck
       /\ mkind' = "cmp" /\ mg' = g /\ ph' = "idle"
       /\ UNCHANGED <<ck, ak, g, unav, tries, stl, ro, crash, newwedge, ug, lu, anch, cq,
                      sn, wn, sap, wap>>

\* one whole-file writer (strip or switch): mode M, image h; returns whether it landed in ap'
\* the command's handle_command settles a queued cancel ack first (anch' = TRUE)
Writer(M, h, ap) ==
  \/ /\ M \in {"bypass", "via_guard"}
     /\ mem' = h /\ pin' = FALSE
     /\ \E fail \in Fails :
          IF ~fail /\ (M = "bypass" \/ (~PlainRefused /\ BeforeOK))
            THEN PlainWrite(h) /\ ap' = TRUE
            ELSE UNCHANGED <<ch, raw, newwedge, ug, ap>>
     /\ UNCHANGED <<ck, ak, g, mck, mkind, mg, lu>>
  \/ /\ M = "settle"
     /\ \E fail \in Fails :
          IF fail THEN UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, newwedge, ug, lu, ap>>
          ELSE IF CompRA(TRUE)
            THEN IF CompOK
                   THEN /\ ak' = "cmp" /\ g' = g + 1 /\ ck' = h /\ ch' = h /\ raw' = FALSE
                        /\ mem' = h /\ pin' = FALSE /\ mck' = h /\ mkind' = "cmp" /\ mg' = g + 1
                        /\ ap' = TRUE /\ lu' = (lu \/ g # mg)
                        /\ UNCHANGED <<newwedge, ug>>
                   ELSE UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, newwedge, ug, lu, ap>>
            ELSE IF ~PlainRefused /\ BeforeOK
                   THEN PlainWrite(h) /\ mem' = h /\ pin' = FALSE /\ ap' = TRUE
                        /\ UNCHANGED <<ck, ak, g, mck, mkind, mg, lu>>
                   ELSE UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, newwedge, ug, lu, ap>>

Atomic(M) == M # "settle" \/ ACKMODE = "atomic"
StripW == /\ SMODE # "off" /\ Atomic(SMODE) /\ sph = "idle" /\ UNCHANGED aux
          /\ sn < MaxW /\ ph = "idle" /\ mem # "S" /\ ~sap
          /\ sn' = sn + 1 /\ anch' = TRUE /\ Writer(SMODE, "S", sap)
          /\ UNCHANGED <<unav, ph, tries, stl, ro, crash, cq, wn, wap>>
SwitchW == /\ WMODE # "off" /\ Atomic(WMODE) /\ sph = "idle" /\ UNCHANGED aux
           /\ wn < MaxW /\ ph = "idle" /\ mem # "W" /\ ~wap
           /\ wn' = wn + 1 /\ anch' = TRUE /\ Writer(WMODE, "W", wap)
           /\ UNCHANGED <<unav, ph, tries, stl, ro, crash, cq, sn, sap>>

\* environment: a plain write outside every guard (an older binary) moves chat and memory
StaleW == /\ STALE /\ ~stl /\ ph = "idle" /\ sph = "idle" /\ UNCHANGED aux /\ mem = "L" /\ ch = "L"
          /\ stl' = TRUE /\ ch' = "L1" /\ mem' = "L1" /\ raw' = FALSE /\ pin' = FALSE
          /\ UNCHANGED <<ck, ak, g, mck, mkind, mg, unav, ph, tries, ro, crash, newwedge, ug, lu,
                         anch, cq, sn, wn, sap, wap>>
\* reopen / crash: recovery materializes a pending compound; the load pins the raw bytes it read
Reload == LET ch1 == IF ph = "mat" THEN ck ELSE ch
              raw1 == IF ph = "mat" THEN FALSE ELSE raw IN
          /\ ch' = ch1 /\ raw' = raw1 /\ mem' = ch1 /\ pin' = raw1 /\ ph' = "idle"
          /\ IF ck = ch1
               THEN mck' = ck /\ mkind' = ak /\ mg' = g /\ unav' = "no"
               ELSE mck' = "none" /\ mkind' = "none" /\ mg' = 0 /\ unav' = "stale"
          /\ anch' = TRUE
          /\ UNCHANGED <<ck, ak, g, tries, stl, newwedge, ug, lu, cq, sap, wap>>
          \* a wait cut by the crash does not use up the writer's attempt (it runs at its next trigger)
          /\ sn' = (IF sph # "idle" /\ sw = "S" THEN sn - 1 ELSE sn)
          /\ wn' = (IF sph # "idle" /\ sw = "W" THEN wn - 1 ELSE wn)
          \* the actor dies with the process: a waiting reply is ActorUnavailable; the backup
          \* file is durable or absent (a .tmp staging copy is not the backup)
          /\ sph' = "idle" /\ sw' = "-" /\ sres' = "none"
          /\ rep' = (IF rep = "wait" THEN "dropped" ELSE rep)
          /\ UNCHANGED <<bk, bkc, bkf, wi, lie>>
Reopen == ph # "pend" /\ ro < MaxRO /\ ro' = ro + 1 /\ UNCHANGED crash /\ Reload
Crash == (ph = "mat" \/ sph # "idle") /\ crash < MaxCrash /\ crash' = crash + 1 /\ UNCHANGED ro /\ Reload

\* ---- staged settle writer (ACKMODE = "staged") ----
Img(x) == IF x = "S" THEN "S" ELSE "W"
SBegin(x, M, n, ap) ==
  /\ M = "settle" /\ ACKMODE = "staged" /\ sph = "idle" /\ ph = "idle"
  /\ n < MaxW /\ mem # Img(x) /\ ~ap
  /\ sph' = (IF BACKUP = "settle" THEN "bk" ELSE "wr") /\ sw' = x /\ sres' = "none"
  /\ rep' = "wait" /\ anch' = TRUE
  /\ UNCHANGED <<bk, bkc, bkf, wi, lie>>
SBeginS == /\ SMODE # "off" /\ SBegin("S", SMODE, sn, sap) /\ sn' = sn + 1
           /\ UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, ph, tries, stl, ro,
                           crash, newwedge, ug, lu, cq, wn, sap, wap>>
SBeginW == /\ WMODE # "off" /\ SBegin("W", WMODE, wn, wap) /\ wn' = wn + 1
           /\ UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, ph, tries, stl, ro,
                           crash, newwedge, ug, lu, cq, sn, sap, wap>>
\* a persistence-worker step runs unless it needs the blocked actor
PReady == PDEP = "none"
PBackup ==
  /\ sph = "bk" /\ PReady
  /\ IF bk = "dur"
       THEN sph' = "wr" /\ UNCHANGED <<bk, bkc, bkf, rep>>
       ELSE \/ /\ bkc' = ch /\ bk' = "dur" /\ sph' = "wr" /\ UNCHANGED <<bkf, rep>>
            \/ /\ BKFAIL /\ bkf < MaxBkF /\ bkf' = bkf + 1 /\ sph' = "idle"
               /\ rep' = (IF rep = "wait" THEN "failed" ELSE rep) /\ UNCHANGED <<bk, bkc>>
  /\ UNCHANGED <<sw, sres, wi, lie>>
  \* a refused backup (bounded by MaxBkF) does not use up the attempt either
  /\ sn' = (IF sph' = "idle" /\ sw = "S" THEN sn - 1 ELSE sn)
  /\ wn' = (IF sph' = "idle" /\ sw = "W" THEN wn - 1 ELSE wn)
  /\ UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, ph, tries, stl, ro, crash,
                 newwedge, ug, lu, anch, cq, sap, wap>>
PWrite ==
  /\ sph = "wr" /\ PReady /\ sph' = "ack"
  /\ \E fail \in Fails :
       IF fail THEN sres' = "no" /\ UNCHANGED <<ch, raw, ck, ak, g, newwedge, ug, lu>>
       ELSE IF CompRA(TRUE)
         THEN IF CompOK
                THEN /\ ak' = "cmp" /\ g' = g + 1 /\ ck' = Img(sw) /\ ch' = Img(sw) /\ raw' = FALSE
                     /\ lu' = (lu \/ g # mg) /\ sres' = "cmp" /\ UNCHANGED <<newwedge, ug>>
                ELSE sres' = "no" /\ UNCHANGED <<ch, raw, ck, ak, g, newwedge, ug, lu>>
         ELSE IF ~PlainRefused /\ BeforeOK
                THEN PlainWrite(Img(sw)) /\ sres' = "plain" /\ UNCHANGED <<ck, ak, g, lu>>
                ELSE sres' = "no" /\ UNCHANGED <<ch, raw, ck, ak, g, newwedge, ug, lu>>
  \* sap / wap: the strip / projection is on disk (a reopen before the ack still keeps it)
  /\ sap' = (sap \/ (sw = "S" /\ sres' # "no")) /\ wap' = (wap \/ (sw = "W" /\ sres' # "no"))
  /\ UNCHANGED <<mem, pin, mck, mkind, mg, unav, ph, tries, stl, ro, crash, anch, cq, sn, wn>>
  /\ UNCHANGED <<sw, rep, bk, bkc, bkf, wi, lie>>
SAck ==
  /\ sph = "ack" /\ sph' = "idle" /\ sw' = "-" /\ sres' = "none"
  /\ IF sres \in {"cmp", "plain"}
       THEN /\ mem' = Img(sw) /\ pin' = FALSE
            /\ IF sres = "cmp" THEN mck' = Img(sw) /\ mkind' = "cmp" /\ mg' = g
                               ELSE UNCHANGED <<mck, mkind, mg>>
            /\ rep' = (IF rep = "wait" THEN "applied" ELSE rep)
            \* the reply says Applied: the backup (if kept) must already hold a pre-strip file
            /\ lie' = (lie \/ (BACKUP = "settle" /\ (bk # "dur" \/ bkc \in {"S", "W"})))
       ELSE /\ rep' = (IF rep = "wait" THEN "failed" ELSE rep)
            /\ UNCHANGED <<mem, pin, mck, mkind, mg, lie>>
  /\ UNCHANGED <<ch, raw, ck, ak, g, unav, ph, tries, stl, ro, crash, newwedge, ug, lu, anch, cq, sn, wn,
                 sap, wap>>
  /\ UNCHANGED <<bk, bkc, bkf, wi>>
\* PDEP = "actor": the persist and the landed read both time out (5 s each); outcome unknown
PTimeout ==
  /\ sph \in {"bk", "wr"} /\ ~PReady
  /\ sph' = "idle" /\ sw' = "-" /\ unav' = "indet" /\ wi' = TRUE
  /\ rep' = (IF rep = "wait" THEN "failed" ELSE rep)
  /\ UNCHANGED <<sres, bk, bkc, bkf, lie>>
  /\ UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, ph, tries, stl, ro, crash,
                 newwedge, ug, lu, anch, cq, sn, wn, sap, wap>>
Abort == /\ ABORT /\ rep = "wait" /\ rep' = "dropped"
         /\ UNCHANGED <<sph, sw, sres, bk, bkc, bkf, wi, lie>> /\ UNCHANGED base
Staged == SBeginS \/ SBeginW \/ PBackup \/ PWrite \/ SAck \/ PTimeout \/ Abort

Next == Start \/ CancelRewrite \/ Settle \/ Mat \/ StripW \/ SwitchW \/ StaleW \/ Reopen \/ Crash
        \/ Staged
Spec == Init /\ [][Next]_vars /\ WF_vars(Start) /\ WF_vars(Settle) /\ WF_vars(Mat)
             /\ WF_vars(StripW) /\ WF_vars(SwitchW)
             /\ WF_vars(SBeginS) /\ WF_vars(SBeginW) /\ WF_vars(PBackup) /\ WF_vars(PWrite)
             /\ WF_vars(SAck) /\ WF_vars(PTimeout)

TypeOK == /\ ch \in Hist /\ ck \in Hist /\ mem \in Hist /\ mck \in Hist \cup {"none"}
          /\ ak \in {"head", "cmp"} /\ raw \in BOOLEAN /\ pin \in BOOLEAN
NoNewWedge == ~newwedge
NoUnguardedUnderCompound == ~ug
NoLostUpdate == ~lu
MemChatAgree == (ph = "idle" /\ sph = "idle") => mem = ch
\* a resumed raw file is only ever rewritten through the pin (memory never drops it while the
\* chat file still holds the raw bytes it read)
PinSound == (raw /\ ph = "idle" /\ sph = "idle") => pin
RewriteLandsUnlessIndet == <>(mem = "R" \/ unav = "indet")
StripLands == SMODE # "off" => <>(sap \/ unav = "indet")
SwitchLands == WMODE # "off" => <>(wap \/ unav = "indet")
\* the strip leg leaves the legacy head describing a history the chat no longer has (Stale)
NoStaleStrip == ~(sap /\ ak = "head" /\ ck # ch /\ ~stl)
\* (b1) the in-actor wait never fails native closed, and every wait ends
NoWaitIndet == ~wi
WaitEnds == [](sph # "idle" => <>(sph = "idle"))
\* a waiting reply is answered, dropped by its caller, or lost with the actor; never left hanging
ReplyAnswered == [](rep = "wait" => <>(rep # "wait"))
\* (b2) an Applied strip always has a durable pre-strip backup (BACKUP = "settle")
BackupBeforeApplied == ~lie
\* the backup never holds a stripped or projected history
BackupPreStrip == bkc \notin {"S", "W"}
=============================================================================
