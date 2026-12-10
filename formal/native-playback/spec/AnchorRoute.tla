---------------------------- MODULE AnchorRoute ----------------------------
\* kp-wedge #51 (head 494289bf): which path a rewrite takes when memory's anchored
\* non-compound checkpoint no longer describes memory's history (80b17007), and which plain
\* writes the storage admits under a legacy head (f0d39687).
\*
\* Histories: "L" (loaded), "L1" (after an unguarded plain write outside the settle, e.g. the
\* tests' replace_conversation(_, false), TruncateToPromptIndex, a memory reminder inject),
\* "R" (the rewrite's image). One rewrite (a compaction / spawn install) retried at most MaxTry.
\*
\* ROUTE  "base": no anchor routing, only a compound lineage routes compound (13cc2834,
\*                the pre-B_anchor behaviour; the mutant an "either" assertion must kill)
\*        "cc": anchored non-compound routes compound (cc3546d9 mutations.rs:177)
\*        "el": ... only while the checkpoint matches memory (80b17007 mutations.rs:183)
\* PLAIN  guarded plain storage predicate under authority.json (jsonl/mod.rs:2329):
\*        "af"       refuse only under a compound record (af20dcb5)
\*        "any"      refuse under any authority.json (formal's ea8983a rule)
\*        "el"       refuse under compound, or under a head unless memory knows a checkpoint
\*                   (f0d39687 over_known_checkpoint)
\*        "el_stale" "el", and also admit when memory's bootstrap found the head stale
\*                   (unavailable == StaleHistory)
\*        "stalehead" refuse under compound, or under a head whose checkpoint still describes
\*                   the chat file (storage-side, under the history lock)
\*        "el_tight" "el" with the flag set only when memory's checkpoint is known stale
\*                   (matches_history(before) is Err), not whenever memory has a checkpoint
\*        "el_tight_stale" "el_tight", and also admit when the bootstrap found the head stale
\* UNANCH the cancel-ack window (mutations.rs:1146-1155@494289bf): a cancel transition puts an
\*        unanchored candidate in memory and queues its legacy head; a rewrite queued in the same
\*        command settles (actor/mod.rs:321) before settle_native_cancel_ack (mod.rs:332, the
\*        next command) anchors it, so memory has a matching checkpoint with no rewrite_anchor
EXTENDS Naturals

CONSTANTS ROUTE, PLAIN, BOOTFAIL, STALE, NEWER, UNANCH, MaxRO, MaxCrash, MaxTry

VARIABLES ch, ck, ak, g, mem, mck, mkind, mg, unav, ph, tries, stl, nw, ro, crash,
          newwedge, ug, lu, anch, cq
vars == <<ch, ck, ak, g, mem, mck, mkind, mg, unav, ph, tries, stl, nw, ro, crash,
          newwedge, ug, lu, anch, cq>>

Init == /\ ch = "L" /\ ck = "L" /\ ak = "head" /\ g = 1 /\ mem = "L"
        /\ mck = (IF BOOTFAIL THEN "none" ELSE "L")
        /\ mkind = (IF BOOTFAIL THEN "none" ELSE "head")
        /\ mg = (IF BOOTFAIL THEN 0 ELSE 1)
        /\ unav = (IF BOOTFAIL THEN "indet" ELSE "no")
        /\ ph = "idle" /\ tries = 0 /\ stl = FALSE /\ nw = FALSE /\ ro = 0 /\ crash = 0
        /\ newwedge = FALSE /\ ug = FALSE /\ lu = FALSE /\ anch = TRUE /\ cq = FALSE

\* native_rewrites_are_compound
CompR == \/ mkind = "cmp"
         \/ (ROUTE # "base" /\ mkind = "head" /\ mg > 0 /\ anch /\ (ROUTE = "cc" \/ mck = mem))

\* the rewrite's trigger (compaction / spawn install / guarded replace); intent is take()n
\* handle_command settles a queued cancel ack first (actor/mod.rs:332): memory's checkpoint is
\* anchored before the rewrite of a later command settles
Start == /\ ph = "idle" /\ mem # "R" /\ tries < MaxTry
         /\ ph' = "pend" /\ tries' = tries + 1 /\ anch' = TRUE
         /\ UNCHANGED <<ch, ck, ak, g, mem, mck, mkind, mg, unav, stl, nw, ro, crash, newwedge, ug, lu, cq>>
\* environment + trigger in one command: a cancel transition (ordinary write of an unanchored
\* candidate describing the same history, published first on the FIFO) and a rewrite queued
\* behind it (ensure_conversation_integrity's non-tail repair, the add32 load-cancel stamp)
CancelRewrite == /\ UNANCH /\ ~cq /\ ph = "idle" /\ mem # "R" /\ tries < MaxTry
                 /\ mkind = "head" /\ ak = "head" /\ mck = mem /\ ck = mck /\ g = mg
                 /\ cq' = TRUE /\ anch' = FALSE /\ g' = g + 1 /\ mg' = g + 1
                 /\ ph' = "pend" /\ tries' = tries + 1
                 /\ UNCHANGED <<ch, ck, ak, mem, mck, mkind, unav, stl, nw, ro, crash, newwedge, ug, lu>>

\* compound path: read_native_history (disk head must describe the disk chat, jsonl:1932),
\* checkpoint bytes == memory's (mutations.rs:331), anchor (:367), prepare_rewrite(before)
CompOK == /\ ck = ch
          /\ ck = mck /\ g = mg /\ ak = mkind
          /\ mck = mem
PlainRefused ==
  CASE PLAIN = "af" -> ak = "cmp"
    [] PLAIN = "any" -> TRUE
    [] PLAIN = "el" -> ak = "cmp" \/ mkind = "none"
    [] PLAIN = "el_stale" -> ak = "cmp" \/ (mkind = "none" /\ unav # "stale")
    [] PLAIN = "stalehead" -> ak = "cmp" \/ ck = ch
    [] PLAIN = "el_tight" -> ak = "cmp" \/ ~(mkind # "none" /\ mck # mem)
    [] PLAIN = "el_tight_stale" -> ak = "cmp" \/ ~((mkind # "none" /\ mck # mem)
                                                  \/ (mkind = "none" /\ unav = "stale"))

Settle ==
  /\ ph = "pend"
  /\ IF CompR
       THEN IF CompOK
              THEN /\ ak' = "cmp" /\ g' = g + 1 /\ ck' = "R" /\ ph' = "mat"
                   /\ lu' = (lu \/ g # mg)
                   /\ UNCHANGED <<ch, mem, mck, mkind, mg, newwedge, ug>>
              ELSE /\ ph' = "idle"
                   /\ UNCHANGED <<ch, ck, ak, g, mem, mck, mkind, mg, newwedge, ug, lu>>
       ELSE IF ~PlainRefused /\ ch = mem
              THEN /\ newwedge' = (newwedge \/ (ak = "head" /\ ck = ch))
                   /\ ug' = (ug \/ ak = "cmp")
                   /\ ch' = "R" /\ mem' = "R" /\ ph' = "idle"
                   /\ UNCHANGED <<ck, ak, g, mck, mkind, mg, lu>>
              ELSE /\ ph' = "idle"
                   /\ UNCHANGED <<ch, ck, ak, g, mem, mck, mkind, mg, newwedge, ug, lu>>
  /\ UNCHANGED <<unav, tries, stl, nw, ro, crash, anch, cq>>

\* materialize the compound's image, then the ack installs it in memory
Mat == /\ ph = "mat" /\ ch' = ck /\ mem' = ck /\ mck' = ck /\ mkind' = "cmp" /\ mg' = g
       /\ ph' = "idle"
       /\ UNCHANGED <<ck, ak, g, unav, tries, stl, nw, ro, crash, newwedge, ug, lu, anch, cq>>

\* environment: an unguarded plain write outside the settle moves memory and chat, the
\* checkpoint (memory's and disk's) stays describing L
StaleW == /\ STALE /\ ~stl /\ ph = "idle" /\ mem = "L" /\ ch = "L"
          /\ stl' = TRUE /\ ch' = "L1" /\ mem' = "L1"
          /\ UNCHANGED <<ck, ak, g, mck, mkind, mg, unav, ph, tries, nw, ro, crash, newwedge, ug, lu, anch, cq>>
\* environment: another process's ordinary commit republishes the head memory has not seen
Newer == /\ NEWER /\ ~nw /\ ak = "head" /\ ck = ch /\ ph = "idle"
         /\ nw' = TRUE /\ g' = g + 1
         /\ UNCHANGED <<ch, ck, ak, mem, mck, mkind, mg, unav, ph, tries, stl, ro, crash, newwedge, ug, lu, anch, cq>>
\* reopen / crash: recovery materializes a compound, bootstrap reads the head
\* (mutations.rs:490: a stale head -> unavailable StaleHistory, checkpoint stays None)
Reload == LET ch1 == IF ph = "mat" THEN ck ELSE ch IN
          /\ ch' = ch1 /\ mem' = ch1 /\ ph' = "idle"
          /\ IF ck = ch1
               THEN mck' = ck /\ mkind' = ak /\ mg' = g /\ unav' = "no"
               ELSE mck' = "none" /\ mkind' = "none" /\ mg' = 0 /\ unav' = "stale"
          /\ anch' = TRUE
          /\ UNCHANGED <<ck, ak, g, tries, stl, nw, newwedge, ug, lu, cq>>
Reopen == ph # "pend" /\ ro < MaxRO /\ ro' = ro + 1 /\ UNCHANGED crash /\ Reload
Crash == ph = "mat" /\ crash < MaxCrash /\ crash' = crash + 1 /\ UNCHANGED ro /\ Reload

Next == Start \/ CancelRewrite \/ Settle \/ Mat \/ StaleW \/ Newer \/ Reopen \/ Crash
Spec == Init /\ [][Next]_vars /\ WF_vars(Start) /\ WF_vars(Settle) /\ WF_vars(Mat)

TypeOK == /\ ch \in {"L", "L1", "R"} /\ ck \in {"L", "L1", "R"} /\ mem \in {"L", "L1", "R"}
          /\ mck \in {"none", "L", "L1", "R"} /\ ak \in {"head", "cmp"} /\ anch \in BOOLEAN
\* no plain write by the settle broke a head that still described the chat file
NoNewWedge == ~newwedge
NoUnguardedUnderCompound == ~ug
NoLostUpdate == ~lu
MemChatAgree == ph = "idle" => mem = ch
\* the rewrite lands (class A: compaction_not_committed is a violation)
RewriteLands == <>(mem = "R")
\* the rewrite lands unless the bootstrap could not read (fail closed, accepted in SpawnInstall)
RewriteLandsUnlessIndet == <>(mem = "R" \/ unav = "indet")
W_Lands == mem # "R"
\* class B (item 1): the outcome a rewrite over a fresh anchored checkpoint must have. With no
\* stale write, no bootstrap failure, no foreign head and no cancel window, a landed rewrite is
\* the first compound (authority advanced, checkpoint describes R); a legacy head beside R (the
\* tests' old Err(StaleHistory)) is the wedge B_anchor removes.
FreshLandsCompound == (~STALE /\ ~BOOTFAIL /\ ~NEWER /\ ~UNANCH /\ mem = "R" /\ ph = "idle")
                        => (ak = "cmp" /\ ck = "R" /\ mck = "R")
\* class A (item 1): over a checkpoint an earlier plain write made stale, a landed rewrite is
\* the plain replace (the read stays StaleHistory), never a compound
StaleLandsPlain == (stl /\ mem = "R") => ak = "head"
\* witnesses (expected V): a stale outcome after a fresh rewrite exists only under the mutant
W_FreshStale == ~(mem = "R" /\ ak = "head" /\ ck # ch /\ ~stl)
=============================================================================
