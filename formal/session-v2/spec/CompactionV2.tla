---------------------------- MODULE CompactionV2 -----------------------------
EXTENDS Naturals, Sequences
CONSTANT Mutant

\* Entry IDs have no sort order. The call at 2 and result at 3 stay together.
Branch == <<10, 70, 30, 40, 20, 60>>
Targets == {"Codex", "Claude", "Gemini"}
None == "None"
Anchor == "<recent-state-anchor>"
Summary(method, cut) ==
    [base_seq |-> cut, method |-> method,
     canonical_summary_blob |-> IF method = "remote" THEN <<>> ELSE <<"hash", method, cut>>,
     native_compaction_blob |-> IF method = "remote" THEN "opaque" ELSE None,
     provider_replay_through_entry_id |-> IF method = "remote" THEN Branch[4] ELSE None]
Prior == {<<>>, <<Summary("local", 1)>>}
Last(s) == s[Len(s)]

\* Each ineligible warm cache differs from the reusable one in one field.
Hit == [prefix |-> "p", tools |-> "t", ttl |-> 61, vertex |-> FALSE]
Caches == {Hit, [Hit EXCEPT !.prefix = "p2"], [Hit EXCEPT !.tools = "t2"],
           [Hit EXCEPT !.ttl = 60], [Hit EXCEPT !.vertex = TRUE]}

VARIABLES mode, hook, phase, candidate, history, cache, overlay, rewriteSeq,
          requests, outcome, anchor, target, sent, stopGeneration, grace
inputs == <<mode, hook, candidate, cache>>
view == <<target, sent>>
cancel == <<stopGeneration, grace>>
shake == <<overlay, rewriteSeq>>
Init ==
    /\ mode \in {"manual", "auto"} /\ hook \in {"block", "allow"}
    /\ phase = "hook" /\ candidate \in {2, 3, 4} /\ history \in Prior
    /\ cache \in Caches /\ overlay = {} /\ rewriteSeq = 1
    /\ requests = <<>> /\ outcome = None /\ anchor = None
    /\ target = None /\ sent = None /\ stopGeneration = 0 /\ grace = 0

PreCompact ==
    /\ phase = "hook"
    /\ phase' = IF hook = "block" /\
                   (mode = "manual" \/ Mutant = "M_CV2_BlockAuto")
                THEN "blocked" ELSE "shake"
    /\ UNCHANGED <<inputs, history, shake, requests, outcome, anchor, view, cancel>>

\* Reducing a tool payload changes only the overlay and prefix watermark.
\* There is no provider request or blob read in the reduction.
Shake ==
    /\ phase = "shake"
    /\ overlay' = {Branch[3]}
    /\ rewriteSeq' = IF Mutant = "M_CV2_KeepOldWatermark" THEN rewriteSeq ELSE rewriteSeq + 1
    /\ phase' \in {"done", "budget"}
    /\ UNCHANGED <<inputs, history, requests, outcome, anchor, view, cancel>>

Eligible == cache.prefix = "p" /\ cache.tools = "t" /\ ~cache.vertex /\
            (cache.ttl > 60 \/ Mutant = "M_CV2_ReuseExpiredPrefix")
ChooseWarm ==
    /\ phase = "budget"
    /\ \E route \in {"remote", "prefixReuse"} :
        LET use == route = "remote" \/ Eligible
        IN /\ phase' = IF use THEN "warm" ELSE "cold"
           /\ requests' = IF use THEN <<route>> ELSE <<>>
    /\ UNCHANGED <<inputs, history, shake, outcome, anchor, view, cancel>>

Cut == IF candidate = 2 /\ Mutant # "M_CV2_SplitToolPair" THEN 3 ELSE candidate
WarmResponse ==
    /\ phase = "warm"
    /\ outcome' \in {"ok", "error", "toolCall"}
    /\ LET install == outcome' = "ok" \/
                      (Mutant = "M_CV2_InstallToolCall" /\ outcome' = "toolCall")
       IN /\ phase' = IF install THEN "done" ELSE "cold"
          /\ history' = IF install THEN Append(history, Summary(Last(requests), Cut))
                        ELSE history
    /\ UNCHANGED <<inputs, shake, requests, anchor, view, cancel>>

\* Cold work has two slices and a merge. Only the merge can publish a cut.
ColdPass ==
    /\ phase \in {"cold", "recent", "merge"}
    /\ requests' = Append(requests, IF phase = "cold" THEN "older" ELSE phase)
    /\ anchor' = IF phase = "recent" /\ Mutant # "M_CV2_OmitAnchor" THEN Anchor ELSE anchor
    /\ phase' = CASE phase = "cold" -> "recent"
                  [] phase = "recent" -> "merge"
                  [] OTHER -> "done"
    /\ history' = IF phase = "merge" THEN Append(history, Summary("cold", Cut)) ELSE history
    /\ UNCHANGED <<inputs, shake, outcome, view, cancel>>

\* StopGeneration fences responses already in flight. A new turn may start
\* once the worker settles or the five-second abort grace expires.
Stop ==
    /\ phase \in {"warm", "cold", "recent", "merge"}
    /\ phase' = "draining" /\ stopGeneration' = stopGeneration + 1
    /\ UNCHANGED <<inputs, history, shake, requests, outcome, anchor, view, grace>>
Settle ==
    /\ phase = "draining"
    /\ IF grace = 5 THEN phase' = "nextTurn" /\ grace' = grace
       ELSE (phase' = "draining" /\ grace' = grace + 1)
            \/ (phase' = "nextTurn" /\ grace' = grace)
    /\ history' = IF Mutant = "M_CV2_LateSummaryAfterStop" /\ grace = 5
                  THEN Append(history, Summary("cold", Cut)) ELSE history
    /\ UNCHANGED <<inputs, shake, requests, outcome, anchor, view, stopGeneration>>

Native(c, t) == t = "Codex" /\ c.native_compaction_blob # None
Readable(c, t) == c.canonical_summary_blob # <<>> \/ Native(c, t)
RECURSIVE getReadableCompactionEntry(_, _)
getReadableCompactionEntry(i, t) ==
    IF i = 0 THEN 0
    ELSE IF Readable(history[i], t) \/ Mutant = "M_CV2_UnreadableRemoteCompactionSent"
         THEN i ELSE getReadableCompactionEntry(i-1, t)

Project(t) ==
    LET i == getReadableCompactionEntry(Len(history), t)
    IN IF i = 0 THEN [index |-> 0, blob |-> None, tail |-> Branch]
       ELSE LET c == history[i]
                opaque == c.canonical_summary_blob = <<>>
                through == IF opaque /\ Mutant # "M_CV2_IgnoreReplayThrough"
                           THEN c.provider_replay_through_entry_id ELSE Branch[c.base_seq]
                endPos == CHOOSE j \in DOMAIN Branch : Branch[j] = through
            IN [index |-> i,
                blob |-> IF opaque THEN c.native_compaction_blob ELSE c.canonical_summary_blob,
                tail |-> SubSeq(Branch, endPos + 1, Len(Branch))]

Switch ==
    /\ phase \in {"done", "blocked", "nextTurn"}
    /\ target' \in Targets /\ sent' = Project(target')
    /\ UNCHANGED <<inputs, phase, history, shake, requests, outcome, anchor, cancel>>
Next == PreCompact \/ Shake \/ ChooseWarm \/ WarmResponse \/ ColdPass \/ Stop \/ Settle \/ Switch

BaseSeqSplitsNoPair ==
    \A i \in DOMAIN history : history[i].base_seq # 2
CrossProviderCompactionReadableFallback ==
    target # None =>
        /\ \A j \in (sent.index+1)..Len(history) : ~Readable(history[j], target)
        /\ IF sent.index = 0 THEN sent.blob = None /\ sent.tail = Branch
           ELSE LET c == history[sent.index]
                IN IF c.method = "remote"
                   THEN /\ target = "Codex" /\ sent.blob = "opaque"
                        /\ sent.tail = <<20, 60>>
                   ELSE /\ sent.blob = c.canonical_summary_blob
                        /\ sent.tail = SubSeq(Branch, c.base_seq + 1, Len(Branch))
ShakeAdvancesPrefixBindingWatermark ==
    /\ overlay # {} => rewriteSeq > 1
    /\ phase \in {"hook", "shake", "budget"} => requests = <<>> /\ history \in Prior
AutoCompactNeverDeadlockedByHook ==
    phase # "hook" => ((phase = "blocked") = (hook = "block" /\ mode = "manual"))
WarmPrefixReuseFallsBackCleanlyOnToolCall ==
    outcome \in {"toolCall", "error"} =>
        IF phase = "done" THEN Last(history).method = "cold"
        ELSE phase \in {"cold", "recent", "merge", "draining", "nextTurn"} /\ history \in Prior
WarmPrefixReuseRequiresCacheHit ==
    /\ "prefixReuse" \in {requests[i] : i \in DOMAIN requests} => cache = Hit
    /\ \A i \in 2..Len(requests) : requests[i] \notin {"prefixReuse", "remote"}
ColdSummaryHasRecentStateAnchor ==
    \A i \in DOMAIN history : history[i].method = "cold" =>
        /\ anchor = Anchor
        /\ SubSeq(requests, Len(requests)-2, Len(requests)) = <<"older", "recent", "merge">>
CancelledAttemptCannotPublish ==
    stopGeneration > 0 => history \in Prior /\ grace <= 5 /\ phase \in {"draining", "nextTurn"}
=============================================================================
