---------------------------- MODULE HostedReplay ----------------------------
(* hs-u3: ingest, persist and replay of server-executed tool search items  *)
(* on a Responses row with tool_search = "server".                          *)
(* Spec: HOSTED-SEARCH-BRIEF-r1.md Unit 3 (grok-plans@4f9a73d7 :33),       *)
(* live facts :19-21. Brief hs-u3-replay.md (harness-lab).                  *)
(*                                                                          *)
(* Abstraction: an item is a record; only the fields the contracts read     *)
(* are modelled.                                                             *)
(*   k   "user" | "msg" | "tsc" (tool_search_call) | "tso"                  *)
(*       (tool_search_output) | "fc" (function_call) | "fco"                 *)
(*       (function_call_output)                                              *)
(*   ex  "server" | "client" | "na"   execution                              *)
(*   cb  a response-only key (created_by) is present in the item bytes       *)
(*   ns  namespace present (fc only)                                         *)
(*   cid function call_id join key; 0 = null (server discovery items)        *)
(*   t   provider response that produced the item (1..MaxResp)               *)
(* Every fc here is a deferred function loaded by the search in the same    *)
(* response, so every fc needs its namespace (brief :19, :21).              *)
(*                                                                          *)
(* Provider acceptance encodes ONLY the two measured 400s (brief :20-21,   *)
(* refined by HANDOFF-oai-harness.md:32-44, first-party):                   *)
(*   any replayed item carrying created_by  -> "400cb"                       *)
(*   a replayed fc without namespace, its loading output present -> "400ns"  *)
(* Pairing/order failures are NOT assumed to 400 (unmeasured); they are     *)
(* checked as invariants on the request instead.                            *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MaxTurns, MaxResp, MUTANT

Mutants == {"none",
            "replay_created_by",      \* encoder replays raw bytes unstripped
            "strip_discovery_only",   \* strips created_by on tsc/tso, not on fc
            "drop_namespace_ingest",  \* ingest loses fc.namespace (pre-F7)
            "drop_namespace_replay",  \* encoder drops fc.namespace
            "drop_output_ingest",     \* only the call half is persisted
            "skip_server_replay",     \* encoder omits server tso ("no answer")
            "reorder_replay",         \* encoder emits fc before its tso
            "client_answer"}          \* harness answers a server search
ASSUME MUTANT \in Mutants
ASSUME MaxTurns \in 1..4
ASSUME MaxResp \in 1..6

Item(k, ex, cb, ns, cid, t) == [k |-> k, ex |-> ex, cb |-> cb, ns |-> ns, cid |-> cid, t |-> t]

VARIABLES hist, phase, turn, sent, last, nreq, resp, ghostPending
vars == <<hist, phase, turn, sent, last, nreq, resp, ghostPending>>

Kinds == {"user", "msg", "tsc", "tso", "fc", "fco"}
CidMax == 2 * MaxResp

TypeOK ==
  /\ phase \in {"idle", "send", "respond", "answer", "failed"}
  /\ turn \in 0..MaxTurns
  /\ last \in {"none", "200", "400cb", "400ns"}
  /\ nreq \in Nat
  /\ \A i \in 1..Len(hist) : hist[i].k \in Kinds /\ hist[i].cid \in 0..CidMax
  /\ \A i \in 1..Len(sent) : sent[i].k \in Kinds

Init ==
  /\ hist = << >>
  /\ phase = "idle"
  /\ turn = 0
  /\ sent = << >>
  /\ last = "none"
  /\ nreq = 0
  /\ resp = 0
  /\ ghostPending = {}

\* ---- provider response shapes (brief :19) --------------------------------
\* one discovery round: call, output, then the namespaced function_call.
\* two rounds: positional pairing of two null-call_id pairs.
ServerCall(t)   == Item("tsc", "server", TRUE, FALSE, 0, t)
ServerOutput(t) == Item("tso", "server", TRUE, FALSE, 0, t)
NsCall(c, t)    == Item("fc", "na", TRUE, TRUE, c, t)   \* created_by possible here too (oai :35)

Shape(s, t) ==
  CASE s = "text"    -> << Item("msg", "na", FALSE, FALSE, 0, t) >>
    [] s = "search"  -> << ServerCall(t), ServerOutput(t), NsCall(2*t-1, t) >>
    [] s = "search2" -> << ServerCall(t), ServerOutput(t), ServerCall(t), ServerOutput(t),
                           NsCall(2*t-1, t), NsCall(2*t, t) >>

\* ---- ingest (the decode seam + persistence) ------------------------------
IngestOne(it) ==
  IF MUTANT = "drop_namespace_ingest" /\ it.k = "fc" THEN [it EXCEPT !.ns = FALSE] ELSE it

Keep(it) == ~(MUTANT = "drop_output_ingest" /\ it.k = "tso")

RECURSIVE FilterSeq(_)
FilterSeq(s) == IF s = << >> THEN << >>
                ELSE (IF Keep(Head(s)) THEN << IngestOne(Head(s)) >> ELSE << >>) \o FilterSeq(Tail(s))

Ingest(items) == FilterSeq(items)

\* ---- replay encoder -------------------------------------------------------
StripOne(it) ==
  LET a == IF MUTANT = "replay_created_by" \/ (MUTANT = "strip_discovery_only" /\ it.k = "fc")
            THEN it ELSE [it EXCEPT !.cb = FALSE]
  IN  IF MUTANT = "drop_namespace_replay" /\ a.k = "fc" THEN [a EXCEPT !.ns = FALSE] ELSE a

ReplayKeep(it) == ~(MUTANT = "skip_server_replay" /\ it.k = "tso" /\ it.ex = "server")

RECURSIVE EncodeSeq(_)
EncodeSeq(s) ==
  IF s = << >> THEN << >>
  ELSE IF MUTANT = "reorder_replay" /\ Len(s) >= 2 /\ Head(s).k = "tso" /\ s[2].k = "fc"
       THEN << StripOne(s[2]), StripOne(Head(s)) >> \o EncodeSeq(Tail(Tail(s)))
       ELSE (IF ReplayKeep(Head(s)) THEN << StripOne(Head(s)) >> ELSE << >>) \o EncodeSeq(Tail(s))

Replay(h) == EncodeSeq(h)

\* 400ns fires only while the loading tool_search_output is in the request;
\* with the search items removed, a namespace-less fc returned 200
\* (swarm/hosted-search-impl/HANDOFF-oai-harness.md:42-44@0382e12).
\* created_by 400s on tool_search_call, tool_search_output and function_call
\* alike (same handoff :32-36), so any item with cb is a 400.
Provider(s) ==
  IF \E i \in 1..Len(s) : s[i].cb THEN "400cb"
  ELSE IF \E i \in 1..Len(s) : s[i].k = "fc" /\ ~s[i].ns /\
          \E j \in 1..(i-1) : s[j].k = "tso" /\ s[j].ex = "server" /\ s[j].t = s[i].t
       THEN "400ns"
  ELSE "200"

\* ---- actions --------------------------------------------------------------
UserSays ==
  /\ phase = "idle"
  /\ turn < MaxTurns
  /\ turn' = turn + 1
  /\ hist' = Append(hist, Item("user", "na", FALSE, FALSE, 0, turn + 1))
  /\ phase' = "send"
  /\ UNCHANGED <<sent, last, nreq, resp, ghostPending>>

Send ==
  /\ phase = "send"
  /\ sent' = Replay(hist)
  /\ last' = Provider(Replay(hist))
  /\ nreq' = nreq + 1
  /\ phase' = IF Provider(Replay(hist)) = "200" THEN "respond" ELSE "failed"
  /\ UNCHANGED <<hist, turn, resp, ghostPending>>

Respond(s) ==
  /\ phase = "respond"
  /\ resp < MaxResp
  /\ resp' = resp + 1
  /\ hist' = hist \o Ingest(Shape(s, resp + 1))
  /\ phase' = IF s = "text" THEN "idle" ELSE "answer"
  /\ ghostPending' = CASE s = "text" -> {} [] s = "search" -> {2*(resp+1)-1} [] s = "search2" -> {2*(resp+1)-1, 2*(resp+1)}
  /\ UNCHANGED <<turn, sent, last, nreq>>

\* The harness runs each pending function and appends its output.
\* A server discovery item gets no client answer (brief :33), except in the
\* client_answer mutant, which authors a client tso for the server call.
Answer ==
  /\ phase = "answer"
  /\ LET outs == IF Cardinality(ghostPending) = 1
                 THEN << Item("fco", "na", FALSE, FALSE, 2*resp-1, resp) >>
                 ELSE << Item("fco", "na", FALSE, FALSE, 2*resp-1, resp),
                         Item("fco", "na", FALSE, FALSE, 2*resp, resp) >>
         extra == IF MUTANT = "client_answer" THEN << Item("tso", "client", FALSE, FALSE, 0, resp) >> ELSE << >>
     IN hist' = hist \o extra \o outs
  /\ phase' = "send"
  /\ ghostPending' = {}
  /\ UNCHANGED <<turn, sent, last, nreq, resp>>

Done ==
  /\ \/ phase = "failed"
     \/ (phase = "idle" /\ turn = MaxTurns)
     \/ (phase = "respond" /\ resp = MaxResp)   \* budget bound, not a product state
  /\ UNCHANGED vars

Next == UserSays \/ Send \/ (\E s \in {"text", "search", "search2"} : Respond(s)) \/ Answer \/ Done
Spec == Init /\ [][Next]_vars

\* ---- invariants: each one is a brief clause --------------------------------
\* U3-a "replay them verbatim minus created_by" (brief :33, :20)
ReplayStripsResponseOnly == \A i \in 1..Len(sent) : ~sent[i].cb

\* U3-b "keep namespace on the following function_call" (brief :33, :21)
NamespaceKept == \A i \in 1..Len(sent) : sent[i].k = "fc" => sent[i].ns

\* U3-c "keep pairing intact" (brief :33). Null call_id pairs by position:
\* each server call is immediately followed by its server output, of the
\* same response; each server output immediately follows a server call.
ServerPairAdjacent(s) ==
  /\ \A i \in 1..Len(s) : (s[i].k = "tsc" /\ s[i].ex = "server") =>
        /\ i < Len(s) /\ s[i+1].k = "tso" /\ s[i+1].ex = "server" /\ s[i+1].t = s[i].t
  /\ \A i \in 1..Len(s) : (s[i].k = "tso" /\ s[i].ex = "server") =>
        /\ i > 1 /\ s[i-1].k = "tsc" /\ s[i-1].ex = "server" /\ s[i-1].t = s[i].t
\* every function_call has exactly one output after it, and no output is orphaned
FunctionPaired(s) ==
  /\ \A i \in 1..Len(s) : s[i].k = "fc" =>
        Cardinality({j \in 1..Len(s) : j > i /\ s[j].k = "fco" /\ s[j].cid = s[i].cid}) = 1
  /\ \A j \in 1..Len(s) : s[j].k = "fco" =>
        \E i \in 1..(j-1) : s[i].k = "fc" /\ s[i].cid = s[j].cid
\* the discovery that loaded a function precedes the function_call (order kept)
LoadedBeforeCall(s) ==
  \A i \in 1..Len(s) : s[i].k = "fc" =>
     \E j \in 1..(i-1) : s[j].k = "tso" /\ s[j].ex = "server" /\ s[j].t = s[i].t
PairingKept == ServerPairAdjacent(sent) /\ FunctionPaired(sent) /\ LoadedBeforeCall(sent)

\* U3-d "there must be no client answer for server items" (brief :33)
NoClientAnswerForServer == \A i \in 1..Len(hist) : hist[i].k = "tso" => hist[i].ex = "server"

\* Composite: no replay hits either measured 400 (brief :20-21).
NoLive400 == last \notin {"400cb", "400ns"}

\* ---- witnesses: expected VIOLATED on MUTANT = "none" ----------------------
CountK(s, k) == Cardinality({i \in 1..Len(s) : s[i].k = k})
\* a server pair is replayed and the provider (model) accepts it
W_NoServerReplay200 == ~(last = "200" /\ CountK(sent, "tsc") >= 1)
\* two positional pairs from one response replayed and accepted
W_NoDoublePairReplay200 == ~(last = "200" /\ \E t \in 1..MaxResp :
                               Cardinality({i \in 1..Len(sent) : sent[i].k = "tsc" /\ sent[i].t = t}) = 2)
\* namespaced fc replayed and accepted
W_NoNamespacedReplay200 == ~(last = "200" /\ \E i \in 1..Len(sent) : sent[i].k = "fc" /\ sent[i].ns)
\* pairs from two different responses in one accepted request
W_NoMultiTurnReplay200 == ~(last = "200" /\ CountK(sent, "tsc") >= 2 /\
                            \E i, j \in 1..Len(sent) : sent[i].k = "tsc" /\ sent[j].k = "tsc" /\ sent[i].t # sent[j].t)
=============================================================================
