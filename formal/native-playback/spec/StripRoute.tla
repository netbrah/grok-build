---------------------------- MODULE StripRoute -----------------------------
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
EXTENDS Naturals

CONSTANTS PLAIN, SMODE, WMODE, BOOTFAIL, STALE, UNANCH, RAW, WFAIL, MaxRO, MaxCrash, MaxTry, MaxW

VARIABLES ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, ph, tries, stl, ro, crash,
          newwedge, ug, lu, anch, cq, sn, wn, sap, wap
vars == <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, ph, tries, stl, ro, crash,
          newwedge, ug, lu, anch, cq, sn, wn, sap, wap>>

Hist == {"L", "L1", "R", "S", "W"}

Init == /\ ch = "L" /\ raw = RAW /\ ck = "L" /\ ak = "head" /\ g = 1 /\ mem = "L" /\ pin = RAW
        /\ mck = (IF BOOTFAIL THEN "none" ELSE "L")
        /\ mkind = (IF BOOTFAIL THEN "none" ELSE "head")
        /\ mg = (IF BOOTFAIL THEN 0 ELSE 1)
        /\ unav = (IF BOOTFAIL THEN "indet" ELSE "no")
        /\ ph = "idle" /\ tries = 0 /\ stl = FALSE /\ ro = 0 /\ crash = 0
        /\ newwedge = FALSE /\ ug = FALSE /\ lu = FALSE /\ anch = TRUE /\ cq = FALSE
        /\ sn = 0 /\ wn = 0 /\ sap = FALSE /\ wap = FALSE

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

Start == /\ ph = "idle" /\ mem # "R" /\ tries < MaxTry
         /\ ph' = "pend" /\ tries' = tries + 1 /\ anch' = TRUE
         /\ UNCHANGED <<ch, raw, ck, ak, g, mem, pin, mck, mkind, mg, unav, stl, ro, crash,
                        newwedge, ug, lu, cq, sn, wn, sap, wap>>
CancelRewrite == /\ UNANCH /\ ~cq /\ ph = "idle" /\ mem # "R" /\ tries < MaxTry
                 /\ mkind = "head" /\ ak = "head" /\ mck = mem /\ ck = mck /\ g = mg
                 /\ cq' = TRUE /\ anch' = FALSE /\ g' = g + 1 /\ mg' = g + 1
                 /\ ph' = "pend" /\ tries' = tries + 1
                 /\ UNCHANGED <<ch, raw, ck, ak, mem, pin, mck, mkind, unav, stl, ro, crash,
                                newwedge, ug, lu, sn, wn, sap, wap>>

Settle ==
  /\ ph = "pend"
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

Mat == /\ ph = "mat" /\ ch' = ck /\ raw' = FALSE /\ mem' = ck /\ pin' = FALSE /\ mck' = ck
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

StripW == /\ SMODE # "off" /\ sn < MaxW /\ ph = "idle" /\ mem # "S" /\ ~sap
          /\ sn' = sn + 1 /\ anch' = TRUE /\ Writer(SMODE, "S", sap)
          /\ UNCHANGED <<unav, ph, tries, stl, ro, crash, cq, wn, wap>>
SwitchW == /\ WMODE # "off" /\ wn < MaxW /\ ph = "idle" /\ mem # "W" /\ ~wap
           /\ wn' = wn + 1 /\ anch' = TRUE /\ Writer(WMODE, "W", wap)
           /\ UNCHANGED <<unav, ph, tries, stl, ro, crash, cq, sn, sap>>

\* environment: a plain write outside every guard (an older binary) moves chat and memory
StaleW == /\ STALE /\ ~stl /\ ph = "idle" /\ mem = "L" /\ ch = "L"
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
          /\ UNCHANGED <<ck, ak, g, tries, stl, newwedge, ug, lu, cq, sn, wn, sap, wap>>
Reopen == ph # "pend" /\ ro < MaxRO /\ ro' = ro + 1 /\ UNCHANGED crash /\ Reload
Crash == ph = "mat" /\ crash < MaxCrash /\ crash' = crash + 1 /\ UNCHANGED ro /\ Reload

Next == Start \/ CancelRewrite \/ Settle \/ Mat \/ StripW \/ SwitchW \/ StaleW \/ Reopen \/ Crash
Spec == Init /\ [][Next]_vars /\ WF_vars(Start) /\ WF_vars(Settle) /\ WF_vars(Mat)
             /\ WF_vars(StripW) /\ WF_vars(SwitchW)

TypeOK == /\ ch \in Hist /\ ck \in Hist /\ mem \in Hist /\ mck \in Hist \cup {"none"}
          /\ ak \in {"head", "cmp"} /\ raw \in BOOLEAN /\ pin \in BOOLEAN
NoNewWedge == ~newwedge
NoUnguardedUnderCompound == ~ug
NoLostUpdate == ~lu
MemChatAgree == ph = "idle" => mem = ch
\* a resumed raw file is only ever rewritten through the pin (memory never drops it while the
\* chat file still holds the raw bytes it read)
PinSound == (raw /\ ph = "idle") => pin
RewriteLandsUnlessIndet == <>(mem = "R" \/ unav = "indet")
StripLands == SMODE # "off" => <>(sap \/ unav = "indet")
SwitchLands == WMODE # "off" => <>(wap \/ unav = "indet")
\* the strip leg leaves the legacy head describing a history the chat no longer has (Stale)
NoStaleStrip == ~(sap /\ ak = "head" /\ ck # ch /\ ~stl)
=============================================================================
