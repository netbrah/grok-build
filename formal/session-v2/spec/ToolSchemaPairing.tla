-------------------------- MODULE ToolSchemaPairing -------------------------
EXTENDS Naturals, Sequences

CONSTANT Mutant
Profiles == {"grok-build", "codex"}
Wires == {"Responses", "Messages", "Chat", "GenerateContent", "Interactions"}
Strict == {"Messages", "GenerateContent", "Interactions"}
FileEditToolProfile(p) == IF p = "codex" THEN {"apply_patch"} ELSE {"Create", "Edit"}
Registry == <<"A", "B">>
Members(s) == {s[i] : i \in DOMAIN s}

VARIABLES profile, target, live, refused, history, aliases, loaded, fallback, compacted, async, late
route == <<profile, target, live, refused>>
completed == <<history, aliases>>
Init ==
    /\ profile \in Profiles /\ target \in Wires
    /\ live = FileEditToolProfile(profile) /\ refused = FALSE
    /\ history = <<>> /\ loaded = <<>> /\ fallback = FALSE /\ compacted = FALSE
    /\ aliases = [wire \in Wires |-> <<>>]
    /\ async \in {"exec", "notify"} /\ late = FALSE

\* On a switch, keep all completed calls. Turn 1 starts before the first
\* completion. An old adapter cannot constrain the newly advertised tools.
Switch ==
    /\ \E requested \in Profiles, wire \in Wires :
        /\ refused' = (Mutant = "M_TSP_RejectCrossHarnessSwitch" /\
                        history # <<>> /\ requested # profile)
        /\ profile' = IF refused' THEN profile ELSE requested
        /\ target' = IF refused' THEN target ELSE wire
    /\ live' = IF Mutant = "M_TSP_InheritOldProfile" /\ history # <<>>
               THEN FileEditToolProfile(history[1].source) ELSE FileEditToolProfile(profile')
    /\ UNCHANGED <<completed, loaded, fallback, compacted, async, late>>
Load ==
    /\ \E name \in Members(Registry) \ Members(loaded) : loaded' = Append(loaded, name)
    /\ UNCHANGED <<route, completed, fallback, compacted, async, late>>
Compact ==
    /\ history # <<>> /\ ~compacted /\ compacted' = TRUE
    /\ UNCHANGED <<route, completed, loaded, fallback, async, late>>
Reject422 ==
    /\ target = "Responses" /\ profile = "codex" /\ ~fallback
    /\ fallback' = TRUE
    /\ UNCHANGED <<route, completed, loaded, compacted, async, late>>
Intervene ==
    /\ ~late /\ late' = TRUE
    /\ UNCHANGED <<route, completed, loaded, fallback, compacted, async>>

\* Symbols are the characters outside ASCII letters and digits. Identical
\* spellings have identical values, even across generated and provider IDs.
Id(text, n, symbols) == [text |-> text, length |-> n, symbols |-> symbols]
Run(n) == Id("alnum", n, {})
Alias(n) == Id(<<"c-1", "c-2", "c-3">>[n], 3, {"-"})
Dotted == Id("a.b", 3, {"."})
LiteralPipe == Id("a|b", 3, {"|"})
Examples == {<<Run(41), Run(40), Run(450)>>,
             <<Run(65), Run(64), Run(64)>>,
             <<Dotted, Alias(1), LiteralPipe>>}

\* Only a composite from Responses carries an item half. A raw ID can
\* contain a literal pipe even though it too has a syntactic left half.
Encoded(id, item) ==
    IF id = Dotted
    THEN [source |-> "Responses", composite |-> TRUE, left |-> id,
          literal |-> Id(IF item THEN "a.b|i" ELSE "a.b|j", 5, {".", "|"})]
    ELSE [source |-> "Chat", composite |-> FALSE, literal |-> id,
          left |-> IF id = LiteralPipe THEN Run(1) ELSE id]
ProviderId(value) ==
    IF (value.source = "Responses" /\ value.composite) \/ Mutant = "M_TSP_SplitOpaqueId"
    THEN value.left ELSE value.literal

Legal(id, wire) ==
    wire = "Responses" \/
    (id.length \in 1..(IF wire = "Chat" THEN 40 ELSE 64) /\ id.symbols \subseteq {"-", "_"})
Keep(id, wire) ==
    \/ Legal(id, wire)
    \/ wire = "Messages" /\ Mutant = "M_TSP_KeepIllegalId"
    \/ wire = "Chat" /\ id.length = 41 /\ Mutant = "M_TSP_Chat41"
    \/ wire = "GenerateContent" /\ id.length = 65 /\ Mutant = "M_TSP_GenerateContent65"
    \/ wire = "Interactions" /\ id.length = 65 /\ Mutant = "M_TSP_Interactions65"
    \/ id = Dotted /\ Mutant = "M_TSP_KeepPunctuation"

\* Allocate in call-instance order. The faulty two-pass allocator reserves
\* later raw IDs up front and so renames a previously emitted alias.
Fresh(used) ==
    Alias(CHOOSE k \in 1..3 : Alias(k) \notin used /\ \A j \in 1..(k-1) : Alias(j) \in used)
RECURSIVE Allocate(_, _, _)
Allocate(raw, n, wire) ==
    IF n = 0 THEN <<>>
    ELSE LET prior == Allocate(raw, n-1, wire)
             used == Members(prior)
             reserved == IF Mutant = "M_TSP_PrefixAliasDrift"
                         THEN {raw[i] : i \in (n+1)..Len(raw)} ELSE {}
             reuse == Mutant = "M_TSP_ReuseProviderId" /\ raw[n] \in Members(SubSeq(raw, 1, n-1))
             next == IF Keep(raw[n], wire) /\ (raw[n] \notin used \/ reuse)
                     THEN raw[n] ELSE Fresh(used \cup reserved)
         IN Append(prior, next)
Project(items, wire) ==
    Allocate([i \in DOMAIN items |-> ProviderId(items[i].call)], Len(items), wire)

Complete ==
    /\ Len(history) < 3
    /\ \E name \in live, ids \in Examples :
        /\ IF history = <<>> THEN TRUE ELSE ids[1] = history[1].provider_id
        /\ LET i == Len(history) + 1
               key == << <<1, 0>>, <<1, 1>>, <<2, 0>> >>[i]
               call == [source |-> profile, name |-> name, instance |-> key,
                        provider_id |-> ids[i], call |-> Encoded(ids[i], TRUE),
                        result |-> Encoded(ids[i], FALSE), is_error |-> i # 2,
                        tool_deps |-> IF i = 1 THEN {"A"} ELSE {"B"}, mixed |-> i = 2]
           IN history' = Append(history, call)
    /\ aliases' = [wire \in Wires |-> Project(history', wire)]
    /\ UNCHANGED <<route, loaded, fallback, compacted, async, late>>
Next == Switch \/ Load \/ Reject422 \/ Intervene \/ Complete \/ Compact

Kind(name) ==
    IF name = "apply_patch" /\ target = "Responses" /\
       (~fallback \/ Mutant = "M_TSP_Ignore422")
    THEN "Custom" ELSE "Function"
Encode(name) ==
    LET kind == Kind(name)
    IN [kind |-> kind, format |-> IF kind = "Custom" THEN "Freeform" ELSE "Json",
        sanitize |-> kind = "Function" \/ Mutant = "M_TSP_SanitizeCustom",
        payload |-> IF name = "apply_patch" THEN "V4A" ELSE "args"]

\* Every modeled result carries one image. Chat represents text-only
\* targets. Messages moves an error image to a following user block.
ImageSlot(error) ==
    IF target = "Chat" THEN "text placeholder"
    ELSE IF target = "Messages" /\ error /\ Mutant # "M_TSP_ErrorImage"
         THEN "user image" ELSE "result image"

Tier == CASE target = "Responses" -> 1 [] target = "Messages" -> 2 [] OTHER -> 3
Deferred ==
    [schemas |-> CASE Tier = 1 -> <<>>
                   [] Tier = 2 -> SelectSeq(Registry, LAMBDA tool : tool \in Members(loaded))
                   [] OTHER -> loaded,
     placeholder |-> Tier = 2 /\ loaded = <<>> /\
                       (history = <<>> \/ Mutant = "M_TSP_RepeatPlaceholder"),
     client_search |-> Tier = 1,
     additional_tools |-> IF Tier = 1 /\ (history = <<>> \/ compacted)
                          THEN loaded ELSE <<>>]

\* Per-item dependencies refer to the accompanying ToolSearch result.
\* Mixed content has no lossless tool_reference lowering.
Discovery(item) ==
    IF ~(item.tool_deps \subseteq Members(loaded)) /\ Mutant # "M_TSP_IgnoreToolDeps"
    THEN "text"
    ELSE CASE Tier = 1 -> "tool_search_output"
           [] Tier = 2 /\ ~item.mixed -> "tool_reference"
           [] OTHER -> "text"
Pair(item, id) ==
    LET result == IF Mutant = "M_TSP_MatchItemHalf" THEN item.result.literal
                  ELSE ProviderId(item.result)
    IN [name |-> item.name, args |-> Encode(item.name), instance |-> item.instance,
        call_id |-> id, result_id |-> IF result = ProviderId(item.call) THEN id ELSE result,
        image |-> ImageSlot(item.is_error), discovery |-> Discovery(item)]
Accepted ==
    IF Mutant = "M_TSP_DropForeignPair"
    THEN SelectSeq(history, LAMBDA item : item.source = profile) ELSE history
Pairs == [i \in DOMAIN Accepted |-> Pair(Accepted[i], aliases[target][i])]

\* A strict wire gets one close before the intervening user. Each later
\* output carries its original call identity without opening a new pair.
Event(kind, id, data) == [kind |-> kind, id |-> id, content |-> data]
Call == Event("call", async, "")
User == Event("user", "", "interjection")
Result == Event("result", async, "output")
Closed == Event("result", async, "pending")
Observation == Event("observation", async, "output")
Lower ==
    IF ~late THEN <<Call, Result>>
    ELSE IF target \in Strict /\ Mutant # "M_TSP_LateToolResult"
         THEN <<Call, Closed, User, Observation>>
         ELSE <<Call, User, Result>>

HistoricalForeignToolProfileReplaysCleanly ==
    /\ ~refused /\ Len(Pairs) = Len(history)
    /\ \A i \in DOMAIN history :
        /\ Pairs[i].name = history[i].name
        /\ Pairs[i].instance = history[i].instance
LiveToolProfileIndependentOfHistory ==
    live = IF profile = "codex" THEN {"apply_patch"} ELSE {"Create", "Edit"}
ToolCallIdConformsToTargetRegex ==
    \A i \in DOMAIN Pairs : Legal(Pairs[i].call_id, target) /\ Legal(Pairs[i].result_id, target)
ToolCallIdSourceProvenance ==
    \A i \in DOMAIN history :
        /\ ProviderId(history[i].call) = history[i].provider_id
        /\ ProviderId(history[i].result) = history[i].provider_id
ToolCallAliasPrefixStable ==
    \A k \in 1..(Len(history)-1) :
        SubSeq(aliases[target], 1, k) = Project(SubSeq(history, 1, k), target)
ToolCallResultBijection ==
    \A i \in DOMAIN Pairs :
        /\ Pairs[i].call_id = Pairs[i].result_id
        /\ \A j \in 1..(i-1) : Pairs[i].call_id # Pairs[j].call_id
NoImageInAnthropicErrorResult ==
    \A i \in DOMAIN Pairs :
        /\ target = "Messages" /\ history[i].is_error => Pairs[i].image = "user image"
        /\ target = "Chat" => Pairs[i].image = "text placeholder"
AdjacencySafeExecNotifyLowering ==
    /\ Lower[1] = Call
    /\ Len(SelectSeq(Lower, LAMBDA e : e.kind = "result")) = 1
    /\ target \in Strict => Lower[2].kind = "result" /\ Lower[2].id = async
    /\ late /\ target \in Strict =>
        /\ Len(Lower) = 4 /\ Lower[3] = User
        /\ Lower[4].kind = "observation" /\ Lower[4].id = async /\ Lower[4].content = "output"
    /\ ~late => Lower[2] = Result
PerItemToolDeps ==
    \A i \in DOMAIN Pairs :
        LET item == history[i]
            shape == Pairs[i].discovery
            available == item.tool_deps \subseteq Members(loaded)
        IN /\ (shape = "tool_reference") = (available /\ Tier = 2 /\ ~item.mixed)
           /\ (shape = "tool_search_output") = (available /\ Tier = 1)
           /\ Tier = 3 => shape = "text"
ThreeTierDeferredProjection ==
    CASE Tier = 1 -> /\ Deferred.client_search /\ Deferred.schemas = <<>>
                     /\ Deferred.additional_tools = IF history = <<>> \/ compacted
                                                    THEN loaded ELSE <<>>
      [] Tier = 2 -> /\ Members(Deferred.schemas) = Members(loaded)
                     /\ Len(loaded) = 2 => Deferred.schemas = Registry
                     /\ Deferred.placeholder = (history = <<>> /\ loaded = <<>>)
      [] OTHER -> Deferred.schemas = loaded /\ ~Deferred.placeholder
ApplyPatchParity ==
    LET patch == Encode("apply_patch")
    IN /\ patch.payload = "V4A"
       /\ (patch.format = "Freeform") = (target = "Responses" /\ ~fallback)
       /\ \A i \in DOMAIN Pairs : Pairs[i].name = "apply_patch" => Pairs[i].args = patch
OnlyFunctionsSanitized ==
    \A i \in DOMAIN Pairs :
        LET args == Pairs[i].args IN args.sanitize = (args.kind = "Function")
=============================================================================
