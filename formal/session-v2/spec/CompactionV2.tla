---------------------------- MODULE CompactionV2 -----------------------------
EXTENDS Naturals, Sequences
CONSTANT Mutant

\* Ordered branch of unordered IDs. 30 and 40 are a call and its result.
\* 90 is a fresh entry, including when it replaces 70 at position two.
Original == <<10, 70, 30, 40, 20, 60>>
Pairs == {<<30, 40>>}
Fresh == 90
Last(s) == s[Len(s)]
Members(s) == {s[i] : i \in DOMAIN s}
Position(s, id) ==
    IF id \in Members(s) THEN CHOOSE i \in DOMAIN s : s[i] = id ELSE 0
Closed(s, pos) ==
    LET prefix == Members(SubSeq(s, 1, pos))
    IN pos \in DOMAIN s /\ \A p \in Pairs : (p[1] \in prefix) = (p[2] \in prefix)

Source ==
    [provider_id |-> "OpenAI", wire |-> "Responses", endpoint_origin |-> "public",
     wire_model_id |-> "Codex", account_scope |-> "team", enc_affinity_pin |-> "key1",
     responses_framing |-> "standard", thinking_enabled |-> TRUE,
     replay_affecting_betas |-> {}]
NoTarget == [Source EXCEPT !.provider_id = "None"]
Targets ==
    {Source, [Source EXCEPT !.provider_id = "proxy"], [Source EXCEPT !.wire = "Chat"],
     [Source EXCEPT !.endpoint_origin = "alternate"], [Source EXCEPT !.wire_model_id = "other"],
     [Source EXCEPT !.account_scope = "other"], [Source EXCEPT !.enc_affinity_pin = "key2"],
     [Source EXCEPT !.responses_framing = "lite"], [Source EXCEPT !.thinking_enabled = FALSE],
     [Source EXCEPT !.replay_affecting_betas = {"beta"}],
     [Source EXCEPT !.provider_id = "Anthropic", !.wire = "Messages", !.wire_model_id = "Claude"],
     [Source EXCEPT !.provider_id = "Google", !.wire = "GenerateContent", !.wire_model_id = "Gemini"]}

None == "None"
Anchor == "<recent-state-anchor>"
Summary(method, cut, canonical, nativeId, binding) ==
    [base_seq |-> cut, canonical_through_entry_id |-> Original[cut],
     method |-> method, source_binding |-> binding,
     canonical_summary_blob |-> IF canonical THEN method ELSE None,
     native_compaction_blob |-> IF nativeId # 0 THEN "opaque" ELSE None,
     provider_replay_through_entry_id |-> nativeId]
Prior == {<<>>, <<Summary("local", 1, TRUE, 0, Source)>>}

\* Each ineligible warm cache differs from the reusable one in one field.
Hit == [prefix |-> "p", tools |-> "t", ttl |-> 61, vertex |-> FALSE]
Caches == {Hit, [Hit EXCEPT !.prefix = "p2"], [Hit EXCEPT !.tools = "t2"],
           [Hit EXCEPT !.ttl = 60], [Hit EXCEPT !.vertex = TRUE]}

VARIABLES mode, hook, phase, candidate, history, cache, overlay, rewriteSeq,
          requests, outcome, anchor, target, sent, stopGeneration, grace,
          branch, headRevision, attempt, restored
inputs == <<mode, hook, candidate, cache>>
view == <<target, sent, restored>>
cancel == <<stopGeneration, grace>>
shake == <<overlay, rewriteSeq>>
work == <<inputs, branch, headRevision, attempt>>
Snapshot == [head |-> Last(branch), revision |-> headRevision,
             rewrite |-> rewriteSeq, stop |-> stopGeneration, source_binding |-> Source]

Init ==
    /\ mode \in {"manual", "auto"} /\ hook \in {"block", "allow"}
    /\ phase = "hook" /\ candidate \in {2, 3, 5} /\ history \in Prior
    /\ cache \in Caches /\ overlay = {} /\ rewriteSeq = 1
    /\ requests = <<>> /\ outcome = None /\ anchor = None
    /\ target = NoTarget /\ sent = None /\ stopGeneration = 0 /\ grace = 0
    /\ branch = Original /\ headRevision = 0 /\ attempt = None /\ restored = <<>>

PreCompact ==
    /\ phase = "hook"
    /\ phase' = IF hook = "block" /\
                   (mode = "manual" \/ Mutant = "M_CV2_BlockAuto")
                THEN "blocked" ELSE "shake"
    /\ UNCHANGED <<work, history, shake, requests, outcome, anchor, view, cancel>>

\* Reducing a tool payload changes only the overlay and prefix watermark.
Shake ==
    /\ phase = "shake"
    /\ overlay' = {Original[4]}
    /\ rewriteSeq' = IF Mutant = "M_CV2_KeepOldWatermark" THEN rewriteSeq ELSE rewriteSeq + 1
    /\ phase' \in {"done", "budget"}
    /\ UNCHANGED <<work, history, requests, outcome, anchor, view, cancel>>

Eligible == cache.prefix = "p" /\ cache.tools = "t" /\ ~cache.vertex /\
            (cache.ttl > 60 \/ Mutant = "M_CV2_ReuseExpiredPrefix")
ChooseWarm ==
    /\ phase = "budget"
    /\ attempt' = Snapshot
    /\ \E route \in {"remote", "prefixReuse"} :
        LET use == route = "remote" \/ Eligible
        IN /\ phase' = IF use THEN "warm" ELSE "cold"
           /\ requests' = IF use THEN <<route>> ELSE <<>>
    /\ UNCHANGED <<inputs, branch, headRevision, history, shake, outcome, anchor, view, cancel>>

\* Interleave a new turn or an overlay rewrite with a pending provider response.
AdvanceHead ==
    /\ phase \in {"warm", "merge"} /\ Snapshot = attempt
    /\ branch' = Append(branch, Fresh) /\ headRevision' = headRevision + 1
    /\ UNCHANGED <<inputs, attempt, phase, history, shake, requests, outcome, anchor, view, cancel>>

\* Returning to the original head ID does not revive an older attempt.
RestoreHead ==
    /\ phase \in {"warm", "merge"} /\ Last(branch) = Fresh
    /\ branch' = Original /\ headRevision' = headRevision + 1
    /\ UNCHANGED <<inputs, attempt, phase, history, shake, requests, outcome, anchor, view, cancel>>
Rewrite ==
    /\ phase \in {"warm", "merge"} /\ Snapshot = attempt
    /\ rewriteSeq' = rewriteSeq + 1 /\ overlay' = overlay \cup {Original[1]}
    /\ UNCHANGED <<work, phase, history, requests, outcome, anchor, view, cancel>>

Cut == IF Closed(Original, candidate) \/ Mutant = "M_CV2_SplitToolPair"
       THEN candidate ELSE candidate + 1
Current ==
    /\ Mutant = "M_CV2_PublishAfterHeadChange" \/
        (attempt.head = Last(branch) /\
         (attempt.revision = headRevision \/ Mutant = "M_CV2_IgnoreHeadRevision"))
    /\ attempt.rewrite = rewriteSeq \/ Mutant = "M_CV2_PublishAfterRewrite"
    /\ attempt.stop = stopGeneration \/ Mutant = "M_CV2_LateSummaryAfterStop"
Publish(method, canonical, nativeId) ==
    LET binding == IF Mutant = "M_CV2_RelabelSource"
                   THEN [attempt.source_binding EXCEPT !.account_scope = "other"]
                   ELSE attempt.source_binding
        c == Summary(method, Cut, canonical, nativeId, binding)
        record == IF Mutant = "M_CV2_RelabelCanonical"
                  THEN [c EXCEPT !.canonical_through_entry_id = Original[1]] ELSE c
    IN IF Current THEN Append(history, record) ELSE history

\* A remote result may include a portable summary and its own replay cursor.
\* A provider cursor inside a pair forces the cold path.
WarmResponse ==
    /\ phase = "warm"
    /\ outcome' \in {"ok", "error", "toolCall"}
    /\ LET route == Last(requests)
           install == outcome' = "ok" \/ (Mutant = "M_CV2_InstallToolCall" /\ outcome' = "toolCall")
           replies == IF route = "remote" /\ install
                      THEN [canonical : BOOLEAN, cursor : {70, 30, 40, 20}]
                      ELSE {[canonical |-> TRUE, cursor |-> 0]}
       IN \E r \in replies :
           LET usable == r.cursor = 0 \/ Closed(Original, Position(Original, r.cursor)) \/
                         Mutant = "M_CV2_SplitNativePair"
           IN /\ phase' = IF install /\ usable THEN "done" ELSE "cold"
              /\ history' = IF install /\ usable THEN Publish(route, r.canonical, r.cursor)
                            ELSE history
    /\ UNCHANGED <<work, shake, requests, anchor, view, cancel>>

\* Cold work has two slices and a merge. Only the merge can publish a cut.
ColdPass ==
    /\ phase \in {"cold", "recent", "merge"}
    /\ requests' = Append(requests, IF phase = "cold" THEN "older" ELSE phase)
    /\ anchor' = IF phase = "recent" /\ Mutant # "M_CV2_OmitAnchor" THEN Anchor ELSE anchor
    /\ phase' = CASE phase = "cold" -> "recent"
                  [] phase = "recent" -> "merge"
                  [] OTHER -> "done"
    /\ history' = IF phase = "merge" THEN Publish("cold", TRUE, 0) ELSE history
    /\ UNCHANGED <<work, shake, outcome, view, cancel>>

\* StopGeneration fences responses already in flight. A new turn may start
\* once the worker settles or the five-second abort grace expires.
Stop ==
    /\ phase \in {"warm", "cold", "recent", "merge"}
    /\ phase' = "draining" /\ stopGeneration' = stopGeneration + 1
    /\ UNCHANGED <<work, history, shake, requests, outcome, anchor, view, grace>>
Settle ==
    /\ phase = "draining"
    /\ IF grace = 5 THEN phase' = "nextTurn" /\ grace' = grace
       ELSE (phase' = "draining" /\ grace' = grace + 1)
            \/ (phase' = "nextTurn" /\ grace' = grace)
    /\ history' = IF grace = 5 THEN Publish("cold", TRUE, 0) ELSE history
    /\ UNCHANGED <<work, shake, requests, outcome, anchor, view, stopGeneration>>

\* Drop transient worker state before replay.
Reopen ==
    /\ phase \in {"done", "blocked", "nextTurn"}
    /\ phase' = "replay" /\ attempt' = None
    /\ mode' = "auto" /\ hook' = "allow" /\ candidate' = 2 /\ cache' = Hit
    /\ grace' = 0 /\ outcome' = None
    /\ UNCHANGED <<history, branch, headRevision, shake, requests, anchor, view, stopGeneration>>

\* Exercise the reader separately with an untrusted record whose canonical
\* or native cursor splits a pair. Branch edits below use published data only.
Restore ==
    /\ phase = "replay" /\ history \notin Prior /\ branch = Original
    /\ target = NoTarget /\ restored = <<>>
    /\ restored' \in {<<Summary("remote", 3, TRUE, 40, Source)>>,
                      <<Summary("remote", 2, TRUE, 30, Source)>>}
    /\ UNCHANGED <<work, phase, history, shake, requests, outcome, anchor, target, sent, cancel>>

Rewind ==
    /\ phase = "replay" /\ branch = Original /\ target = NoTarget
    /\ restored = <<>> /\ headRevision = 0 /\ headRevision' = 1
    /\ \E pos \in {1, 2, 4} : branch' = SubSeq(branch, 1, pos)
    /\ UNCHANGED <<inputs, attempt, phase, history, shake, requests, outcome, anchor, view, cancel>>
AppendTurn ==
    /\ phase = "replay" /\ Len(branch) < Len(Original) /\ Last(branch) # Fresh /\ target = NoTarget
    /\ branch' = Append(branch, Fresh) /\ headRevision' = headRevision + 1
    /\ UNCHANGED <<inputs, attempt, phase, history, shake, requests, outcome, anchor, view, cancel>>

Checkpoints == history \o restored
Matches(b, t) ==
    CASE Mutant = "M_CV2_IgnoreAccount" -> [t EXCEPT !.account_scope = b.account_scope] = b
      [] Mutant = "M_CV2_IgnoreOrigin" -> [t EXCEPT !.endpoint_origin = b.endpoint_origin] = b
      [] Mutant = "M_CV2_IgnorePin" -> [t EXCEPT !.enc_affinity_pin = b.enc_affinity_pin] = b
      [] OTHER -> t = b \/ Mutant = "M_CV2_UnreadableRemoteCompactionSent"
Cursor(id, oldPos, mutant) ==
    IF Mutant = mutant /\ Last(branch) = Fresh /\ oldPos \in DOMAIN branch
    THEN oldPos ELSE Position(branch, id)
Projection(i, blob, pos) ==
    [index |-> i, blob |-> blob, through |-> IF pos = 0 THEN 0 ELSE branch[pos],
     tail |-> IF Mutant = "M_CV2_DropNewTail" /\ pos # 0 /\ Last(branch) = Fresh
              THEN SubSeq(branch, pos + 1, Len(branch)-1)
              ELSE SubSeq(branch, pos + 1, Len(branch))]
RECURSIVE Project(_, _)
Project(i, t) ==
    IF i = 0 THEN Projection(0, None, 0)
    ELSE LET c == Checkpoints[i]
             id == c.provider_replay_through_entry_id
             n == Cursor(id, Position(Original, id), "M_CV2_NativeByPosition")
             k == Cursor(c.canonical_through_entry_id, c.base_seq, "M_CV2_CanonicalByPosition")
             native == c.native_compaction_blob # None /\ Matches(c.source_binding, t)
                       /\ n # 0 /\ (Closed(branch, n) \/ Mutant = "M_CV2_TrustNativeSplit")
             canonical == c.canonical_summary_blob # None /\ k # 0
                          /\ (Closed(branch, k) \/ Mutant = "M_CV2_TrustCanonicalSplit")
                          /\ (c.method # "remote" \/ Mutant # "M_CV2_SkipRemoteSummary")
         IN IF native THEN Projection(i, c.native_compaction_blob,
                                      IF Mutant = "M_CV2_IgnoreReplayThrough" THEN k ELSE n)
            ELSE IF canonical THEN Projection(i, c.canonical_summary_blob, k)
            ELSE Project(i-1, t)

Switch ==
    /\ phase = "replay" /\ target = NoTarget
    /\ target' \in Targets /\ sent' = Project(Len(Checkpoints), target')
    /\ UNCHANGED <<work, phase, history, shake, requests, outcome, anchor, cancel, restored>>
Finish ==
    /\ phase = "replay" /\ target # NoTarget
    /\ target' = NoTarget /\ sent' = None
    /\ UNCHANGED <<work, phase, history, shake, requests, outcome, anchor, cancel, restored>>
Next == PreCompact \/ Shake \/ ChooseWarm \/ AdvanceHead \/ RestoreHead \/ Rewrite \/
        WarmResponse \/ ColdPass \/ Stop \/ Settle \/ Reopen \/ Restore \/ Rewind \/
        AppendTurn \/ Switch \/ Finish

\* Check persisted records at their source, before any branch edits.
BaseSeqSplitsNoPair ==
    \A i \in DOMAIN history : history[i].canonical_through_entry_id # 30
NativeCursorSplitsNoPair ==
    \A i \in DOMAIN history : history[i].provider_replay_through_entry_id # 30
CheckpointProvenance ==
    \A i \in DOMAIN history :
        LET c == history[i]
        IN /\ c.source_binding = Source
           /\ c.canonical_through_entry_id = Original[c.base_seq]
           /\ c.native_compaction_blob # None => c.provider_replay_through_entry_id \in Members(Original)
PublishedFromCurrentSnapshot ==
    phase # "replay" /\ history \notin Prior => attempt = Snapshot

\* Independent oracle. On these branches every cut except the call itself
\* is pair-closed. Establish the suffix directly from the ID on this branch.
Legal(id) == id \in Members(branch) \ {30}
CanSendNative(c) ==
    c.native_compaction_blob # None /\ c.source_binding = target /\ Legal(c.provider_replay_through_entry_id)
CanSendCanonical(c) ==
    c.canonical_summary_blob # None /\ Legal(c.canonical_through_entry_id)
CrossProviderCompactionReadableFallback ==
    target # NoTarget =>
        /\ \A j \in (sent.index+1)..Len(Checkpoints) :
             ~CanSendNative(Checkpoints[j]) /\ ~CanSendCanonical(Checkpoints[j])
        /\ IF sent.index = 0 THEN sent.blob = None /\ sent.through = 0 /\ sent.tail = branch
           ELSE LET c == Checkpoints[sent.index]
                IN /\ IF CanSendNative(c)
                      THEN sent.blob = c.native_compaction_blob /\
                           sent.through = c.provider_replay_through_entry_id
                      ELSE CanSendCanonical(c) /\ sent.blob = c.canonical_summary_blob /\
                           sent.through = c.canonical_through_entry_id
                   /\ \E p \in DOMAIN branch :
                        branch[p] = sent.through /\ sent.tail = SubSeq(branch, p+1, Len(branch))
ShakeAdvancesPrefixBindingWatermark ==
    /\ overlay # {} => rewriteSeq > 1
    /\ phase \in {"hook", "shake", "budget"} => requests = <<>> /\ history \in Prior
AutoCompactNeverDeadlockedByHook ==
    phase # "hook" => ((phase = "blocked") = (hook = "block" /\ mode = "manual"))
WarmPrefixReuseFallsBackCleanlyOnToolCall ==
    outcome \in {"toolCall", "error"} =>
        IF phase = "done" /\ attempt = Snapshot THEN Last(history).method = "cold"
        ELSE phase \in {"cold", "recent", "merge", "done", "draining", "nextTurn"} /\ history \in Prior
WarmPrefixReuseRequiresCacheHit ==
    /\ "prefixReuse" \in Members(requests) => cache = Hit
    /\ \A i \in 2..Len(requests) : requests[i] \notin {"prefixReuse", "remote"}
ColdSummaryHasRecentStateAnchor ==
    \A i \in DOMAIN history : history[i].method = "cold" =>
        /\ anchor = Anchor
        /\ SubSeq(requests, Len(requests)-2, Len(requests)) = <<"older", "recent", "merge">>
CancelledAttemptCannotPublish ==
    stopGeneration > 0 => history \in Prior /\ grace <= 5 /\ phase \in {"draining", "nextTurn", "replay"}
=============================================================================
